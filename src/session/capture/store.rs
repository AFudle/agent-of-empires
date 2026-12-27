//! An agent's native conversation store, routed from its declared `store`.

use std::path::{Path, PathBuf};

use anyhow::Result;
use aoe_plugin_api::agent_integration::AgentStoreDeclaration;

/// The identity whose config `agent` reads: an ACP key such as `claude-code` maps to `claude`.
pub fn native_name(agent: &str) -> &str {
    crate::acp::agent_profiles::resolve(agent)
        .native_config_agent
        .unwrap_or(agent)
}

/// Runs `f` on the definition behind `agent`: core's own, else the active plugin
/// declaration for that tool.
pub fn with_active_definition<R>(
    agent: &str,
    f: impl FnOnce(&crate::agents::AgentDef) -> R,
) -> Option<R> {
    let native = native_name(agent);
    if let Some(definition) = crate::agents::native_definition(native) {
        return Some(f(definition));
    }
    crate::plugin::agent_integration::declared_agent(
        crate::plugin::registry(),
        native,
        std::iter::empty(),
    )?
    .with_definition(f)
}

/// The store `agent` declares.
pub fn declared_store(agent: &str) -> Option<AgentStoreDeclaration> {
    with_active_definition(agent, |definition| definition.native_store.cloned()).flatten()
}

/// The identity a store path is compared by: symlinks resolved, a missing
/// leaf compared lexically.
fn identity(path: &Path) -> PathBuf {
    super::canonicalize_allowing_missing_leaf(path).unwrap_or_else(|| path.to_path_buf())
}

/// Whether `dir` is the store's built-in `<home>/<default_dir>`.
pub fn is_default(store: &AgentStoreDeclaration, dir: &Path, home: &Path) -> bool {
    identity(dir) == identity(&home.join(&store.default_dir))
}

/// Whether the default store at `dir` was named rather than left implicit
/// (#4127): by a declaration aliasing it, or by the ambient variable. A
/// declaration spelling `<home>/<default_dir>` itself does not name it.
pub fn is_explicit_route(
    store: &AgentStoreDeclaration,
    dir: &Path,
    home: &Path,
    declared: Option<&Path>,
    ambient: Option<&Path>,
) -> bool {
    if !is_default(store, dir, home) {
        return false;
    }
    let default = home.join(&store.default_dir);
    declared.is_some_and(|declared| {
        is_default(store, declared, home)
            && crate::git::template::lexical_normalize(declared)
                != crate::git::template::lexical_normalize(&default)
    }) || ambient.is_some_and(|ambient| identity(ambient) == identity(dir))
}

/// What decides a launch's store.
pub struct StoreInputs<'a> {
    /// The canonical store a recorded conversation pinned, and whether its
    /// launch exported the default store (`None`: derive it now).
    pub recorded: Option<(&'a Path, Option<bool>)>,
    /// `session.agent_config_dir`.
    pub declared: Option<&'a Path>,
    /// The ambient `config_dir_env` value.
    pub ambient: Option<&'a Path>,
    pub home: Option<&'a Path>,
    /// A container always exports its isolated store.
    pub container: bool,
}

pub struct StoreRoute {
    pub dir: PathBuf,
    /// The store a new conversation would use: canonical when it resolves.
    pub selected: Option<PathBuf>,
    /// What chose `selected`: `agent_config_dir`, `environment` or `default`.
    pub source: &'static str,
    pub default: bool,
    /// Whether the launch sets `config_dir_env` to `dir`.
    pub export: bool,
}

/// Routes the store: recorded > `agent_config_dir` > ambient > default.
/// `canonical` resolves a selector; without a recorded store its error is the result.
pub fn resolve(
    store: &AgentStoreDeclaration,
    inputs: &StoreInputs,
    canonical: impl Fn(&Path) -> Result<PathBuf>,
) -> Result<StoreRoute> {
    let (spelling, source) = match (inputs.declared, inputs.ambient) {
        (Some(dir), _) => (Some(dir.to_path_buf()), "agent_config_dir"),
        (None, Some(dir)) => (Some(dir.to_path_buf()), "environment"),
        (None, None) => (
            inputs.home.map(|home| home.join(&store.default_dir)),
            "default",
        ),
    };
    let resolved = spelling
        .as_deref()
        .map(&canonical)
        .unwrap_or_else(|| Err(anyhow::anyhow!("Cannot determine home directory")));
    let selected = resolved.as_ref().ok().cloned().or(spelling);
    let dir = match inputs.recorded {
        Some((recorded, _)) => recorded.to_path_buf(),
        None => resolved?,
    };
    let default = inputs
        .home
        .is_some_and(|home| is_default(store, &dir, home));
    let explicit = || match inputs.recorded {
        Some((_, Some(exported))) => exported,
        _ => inputs.home.is_some_and(|home| {
            let ambient = inputs.ambient.and_then(|ambient| canonical(ambient).ok());
            is_explicit_route(store, &dir, home, inputs.declared, ambient.as_deref())
        }),
    };
    let export = inputs.container || store.export_default || !default || explicit();
    Ok(StoreRoute {
        dir,
        selected,
        source,
        default,
        export,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_declared_store_routes_by_precedence_and_exports_only_a_named_default() {
        let store = AgentStoreDeclaration {
            config_dir_env: "EXAMPLE_HOME".into(),
            default_dir: ".example".into(),
            export_default: false,
            pin_per_conversation: true,
        };
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let (default, declared, ambient, recorded) = (
            home.join(".example"),
            home.join("declared"),
            home.join("ambient"),
            home.join("recorded"),
        );
        let route = |recorded: Option<(&Path, Option<bool>)>,
                     declared: Option<&Path>,
                     ambient: Option<&Path>| {
            let inputs = StoreInputs {
                recorded,
                declared,
                ambient,
                home: Some(home),
                container: false,
            };
            let route = resolve(&store, &inputs, |path| Ok(path.to_path_buf())).unwrap();
            (route.dir, route.export)
        };
        let all = (Some(declared.as_path()), Some(ambient.as_path()));
        for (recorded, declared_dir, ambient_dir, want) in [
            (
                Some((recorded.as_path(), None)),
                all.0,
                all.1,
                (&recorded, true),
            ),
            (None, all.0, all.1, (&declared, true)),
            (None, None, all.1, (&ambient, true)),
            (None, None, None, (&default, false)),
            (
                Some((default.as_path(), None)),
                None,
                None,
                (&default, false),
            ),
            (
                Some((default.as_path(), Some(true))),
                None,
                None,
                (&default, true),
            ),
            (None, None, Some(default.as_path()), (&default, true)),
        ] {
            assert_eq!(
                route(recorded, declared_dir, ambient_dir),
                (want.0.clone(), want.1)
            );
        }
    }

    /// Every route looks the store up by the name a launch records, so both must agree.
    #[test]
    #[serial_test::serial]
    fn the_lookup_and_the_launch_definition_give_one_store() {
        let app = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(app.path());
        let manifest = |id: &str, tool: &str, extra: &str| {
            format!(
                "id = \"{id}\"\nname = \"Store\"\nversion = \"1.0.0\"\napi_version = 75\n\
                 [[agent_integrations]]\ntool = \"{tool}\"\ncommand = \"{tool}-next\"\n\
                 [agent_integrations.launch]\noneshot_flag = \"-p\"\n{extra}"
            )
        };
        let own = "[agent_integrations.store]\nconfig_dir_env = \"EXAMPLE_HOME\"\n\
                   default_dir = \".example\"\n";
        let omp = "[agent_integrations.launch.resume]\nkind = \"flag\"\nflag = \"--resume\"\n\
                   [agent_integrations.launch.capture]\nbackend = \"omp\"\n\
                   host = \"pane_scoped\"\nsandbox = \"unsupported\"\n";
        for (id, tool, extra, variable) in [
            (
                "aoe.taken",
                "claude",
                String::new(),
                Some("CLAUDE_CONFIG_DIR"),
            ),
            (
                "acme.own",
                "example-own",
                own.to_string(),
                Some("EXAMPLE_HOME"),
            ),
            ("acme.omp", "example-omp", format!("{omp}{own}"), None),
        ] {
            crate::session::test_support::install_agent_plugin(id, &manifest(id, tool, &extra));
            let launched = crate::plugin::agent_integration::declared_agent(
                crate::plugin::registry(),
                tool,
                std::iter::empty(),
            )
            .unwrap_or_else(|| panic!("{tool} is declared"))
            .with_definition(|definition| definition.native_store.cloned())
            .unwrap();
            assert_eq!(declared_store(tool), launched, "{tool}");
            let found = launched.map(|store| store.config_dir_env);
            assert_eq!(found.as_deref(), variable, "{tool}");
        }
    }

    #[test]
    fn claude_keeps_its_bundled_store_under_both_native_names() {
        for name in ["claude", "claude-code"] {
            let store = declared_store(name).expect("bundled Claude declares a store");
            assert_eq!(store.config_dir_env, "CLAUDE_CONFIG_DIR");
            assert_eq!(store.default_dir, ".claude");
        }
    }
}
