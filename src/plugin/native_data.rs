//! An agent's native sessions and MCP servers, read through the plugin that owns the agent.
//!
//! A plugin that declares the call is authoritative: when it fails, the built-in reader is not
//! used and the failure is not read as an empty store.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::acp::resolved_agent::AcpAgentSource;
use crate::session::capture::store::{self, StoreInputs};
use crate::session::config::SessionConfig;
use crate::session::import::{import_binding, ImportableList, ImportableSession};
use crate::session::mcp::mcp_model::{
    read_standard_entries, served_native_path, store_key, NativeInput, NativeRead,
};

pub const LIST_SESSIONS: &str = "sessions.list_native";
pub const LIST_MCP: &str = "mcp.list_native";

/// A call the plugin owning the agent declares.
pub struct NativeCall {
    pub plugin_id: String,
    pub plugin_name: String,
    pub name: &'static str,
    pub params: Value,
    agent: String,
    store: PathBuf,
    /// The plugin and the native config file aoe's own reader would open, which key drift state:
    /// two readers can describe one server differently.
    pub drift_key: String,
}

struct Store {
    dir: PathBuf,
    /// False when the agent runs on its default store with the variable unset.
    exported: bool,
}

/// The agent whose config `agent` reads: `claude-code` is `claude`.
fn native_name(agent: &str) -> &str {
    crate::acp::agent_profiles::resolve(agent)
        .native_config_agent
        .unwrap_or(agent)
}

/// The active plugin that owns `agent`, when it declares `call`, aoe knows the agent's store
/// and this process can have a worker to answer.
fn declaring_owner(agent: &str, call: &str, session: &SessionConfig) -> Option<String> {
    if crate::acp::mcp_rewrite::lacks_plugin_host() {
        return None;
    }
    let native = native_name(agent);
    if session.custom_agents.contains_key(native) {
        return None;
    }
    let registry = super::registry();
    let owner = super::agent_integration::declared_agent(registry.clone(), native, [])
        .map(|declared| declared.plugin_id().to_string())
        .or_else(|| {
            match &crate::acp::AgentRegistry::with_snapshot(&registry)
                .resolved(agent)?
                .source
            {
                AcpAgentSource::Plugin { plugin_id } => Some(plugin_id.clone()),
                AcpAgentSource::Builtin => None,
            }
        })?;
    let declares = registry.active().any(|plugin| {
        plugin.id() == owner
            && plugin
                .manifest
                .provider_calls
                .iter()
                .any(|c| c.name == call)
    });
    if declares && store::declared_store(native).is_none() {
        tracing::debug!(target: "plugin.host", plugin = %owner, call, "no known store; call ignored");
        return None;
    }
    declares.then_some(owner)
}

fn route_store(
    agent: &str,
    declared: Option<&Path>,
    home: Option<&Path>,
    ambient: impl FnOnce(&str) -> Option<PathBuf>,
) -> Result<Store> {
    let declaration = store::declared_store(agent)
        .with_context(|| format!("aoe knows no native store for {agent}"))?;
    let ambient = ambient(&declaration.config_dir_env);
    let inputs = StoreInputs {
        recorded: None,
        declared,
        ambient: ambient.as_deref(),
        home,
        container: false,
    };
    let route = store::resolve(declaration, &inputs, |path| Ok(path.to_path_buf()))?;
    Ok(Store {
        dir: route.dir,
        exported: route.export,
    })
}

/// The store a launch with `input` gives `agent`.
fn mcp_store(agent: &str, session: &SessionConfig, input: &NativeInput) -> Result<Store> {
    let from_session = |variable: &str| {
        input
            .session_env
            .iter()
            .rev()
            .find(|(key, _)| key == variable)
            .map(|(_, value)| PathBuf::from(value))
    };
    if let (Some(dir), Some(declaration)) = (input.config_override, store::declared_store(agent)) {
        // An unexported pin overrides with the home its default store is in.
        let exported = from_session(&declaration.config_dir_env).as_deref() == Some(dir);
        return Ok(Store {
            dir: if exported {
                dir.to_path_buf()
            } else {
                dir.join(&declaration.default_dir)
            },
            exported,
        });
    }
    let home = input
        .session_env
        .iter()
        .rev()
        .find(|(key, _)| key == "HOME")
        .map(|(_, value)| PathBuf::from(value))
        .filter(|home| home.is_absolute())
        .or_else(dirs::home_dir);
    let declared = home
        .as_deref()
        .and_then(|home| session.agent_config_dir_for(agent, home));
    route_store(
        native_name(agent),
        declared.as_deref(),
        home.as_deref(),
        |variable| {
            from_session(variable)
                .filter(|dir| dir.is_absolute())
                .or_else(|| {
                    std::env::var_os(variable)
                        .map(PathBuf::from)
                        .filter(|dir| dir.is_absolute())
                })
        },
    )
}

fn session_config(profile: Option<&str>) -> SessionConfig {
    crate::session::config::profile_config::resolve_config_or_warn(
        &crate::session::config::effective_profile(profile.unwrap_or_default()),
    )
    .session
}

fn native_call(plugin_id: String, name: &'static str, agent: &str, store: Store) -> NativeCall {
    let agent = native_name(agent).to_string();
    let registry = super::registry();
    let plugin = registry.active().find(|plugin| plugin.id() == plugin_id);
    NativeCall {
        plugin_name: plugin.map_or_else(|| plugin_id.clone(), |p| p.manifest.name.clone()),
        plugin_id,
        name,
        params: json!({
            "agent": agent,
            "store": { "dir": store.dir.to_string_lossy(), "exported": store.exported },
        }),
        agent,
        store: store.dir,
        drift_key: String::new(),
    }
}

/// The call that lists `agent`'s importable sessions, or `None` when no plugin provides them.
/// Reads configuration, so call it off the runtime.
pub fn sessions_call(agent: &str, profile: &str) -> Option<Result<NativeCall>> {
    sessions_call_in(agent, profile, |variable| {
        std::env::var_os(variable)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
    })
}

/// [`sessions_call`] for Claude in the store a Client named, which the daemon's environment
/// may not point at. Claude's default store is the one it uses with the variable unset.
pub fn import_sessions_call(profile: &str, dir: &Path) -> Option<Result<NativeCall>> {
    let default = dirs::home_dir().map(|home| home.join(".claude"));
    let named = (default.as_deref() != Some(dir)).then(|| dir.to_path_buf());
    sessions_call_in("claude", profile, |_| named)
}

fn sessions_call_in(
    agent: &str,
    profile: &str,
    ambient: impl FnOnce(&str) -> Option<PathBuf>,
) -> Option<Result<NativeCall>> {
    let plugin_id = declaring_owner(agent, LIST_SESSIONS, &session_config(Some(profile)))?;
    let home = dirs::home_dir();
    let store = route_store(native_name(agent), None, home.as_deref(), ambient);
    Some(store.map(|store| {
        let store = Store {
            dir: crate::session::capture::canonicalize_or_raw(&store.dir),
            ..store
        };
        native_call(plugin_id, LIST_SESSIONS, agent, store)
    }))
}

/// The call that lists `agent`'s MCP servers, or `None` when no plugin provides them.
/// Reads configuration, so call it off the runtime.
pub fn mcp_call(
    agent: &str,
    profile: Option<&str>,
    cwd: Option<&Path>,
    input: &NativeInput,
) -> Option<Result<NativeCall>> {
    let session = session_config(profile);
    let plugin_id = declaring_owner(agent, LIST_MCP, &session)?;
    Some(mcp_store(agent, &session, input).and_then(|store| {
        let file = served_native_path(agent, profile, input.session_env, input.config_override)?;
        let mut call = native_call(plugin_id, LIST_MCP, agent, store);
        call.params["cwd"] = json!(cwd.map(Path::to_string_lossy));
        call.drift_key = format!("plugin:{}:{}", call.plugin_id, store_key(&file));
        Ok(call)
    }))
}

/// [`mcp_call`] for a management surface, which has no session.
pub fn surface_mcp_call(
    agent: &str,
    profile: Option<&str>,
    cwd: Option<&Path>,
) -> Option<Result<NativeCall>> {
    let session_env = crate::session::mcp::mcp_model::session_env_for_discovery(profile);
    let input = NativeInput {
        session_env: &session_env,
        ..Default::default()
    };
    mcp_call(agent, profile, cwd, &input)
}

/// The plugin was asked and gave no usable answer. The error it wraps says why, for the log.
#[derive(Debug, thiserror::Error)]
#[error("the {plugin} plugin failed")]
pub struct PluginFailed {
    /// Its display name.
    pub plugin: String,
}

impl PluginFailed {
    pub fn of(error: &anyhow::Error) -> Option<&Self> {
        error.downcast_ref()
    }

    /// What a user can do when trying again does not help.
    pub fn advice(&self) -> String {
        format!(
            "If it keeps failing, disable the {} plugin and enable it again.",
            self.plugin
        )
    }
}

/// The settings that chose the plugin or the store changed while the plugin answered.
#[derive(Debug, thiserror::Error)]
#[error("the settings for this agent changed while its plugin answered; try again")]
pub struct SettingsChanged;

/// A plugin's answer with the question it answers, since settings can change meanwhile.
pub struct ProviderRead {
    asked: Option<Question>,
    read: Option<Result<NativeRead>>,
}

/// The plugin asked, what it was told, and the drift key of the answer.
pub type Question = (String, Value, String);

impl ProviderRead {
    pub fn new(call: &NativeCall, read: Result<NativeRead>) -> Self {
        Self {
            asked: Some(call.question()),
            read: Some(read),
        }
    }

    /// The answer if [`surface_mcp_call`] would ask the same now, else [`SettingsChanged`].
    /// `None` means that aoe's own reader applies. Reads configuration.
    pub fn if_current(
        self,
        agent: &str,
        profile: Option<&str>,
        cwd: Option<&Path>,
    ) -> Option<Result<NativeRead>> {
        match surface_mcp_call(agent, profile, cwd)? {
            Ok(now) if self.asked == Some(now.question()) => self.read,
            Ok(_) => Some(Err(SettingsChanged.into())),
            Err(e) => Some(Err(e)),
        }
    }

    /// The answer for a launch, which keeps the environment it asked with.
    pub fn for_launch(self) -> Option<Result<NativeRead>> {
        self.read
    }
}

/// How often a plugin is asked while the settings that choose it keep changing.
pub const ASKS: usize = 3;

/// [`read_mcp`] of the call `ask` resolves, asked again when `ask` resolves another one by the
/// time the plugin answered. Also returns what `ask` last resolved with the call.
pub async fn read_mcp_settled<T, E, F>(ask: impl Fn() -> F) -> Result<(T, ProviderRead), E>
where
    F: std::future::Future<Output = Result<(T, Option<Result<NativeCall>>), E>>,
{
    let (mut target, mut call) = ask().await?;
    for _ in 1..ASKS {
        if !matches!(call, Some(Ok(_))) {
            break;
        }
        let read = read_mcp(call).await;
        (target, call) = ask().await?;
        match &call {
            Some(Ok(now)) if read.asked != Some(now.question()) => {}
            _ => return Ok((target, read)),
        }
    }
    Ok((target, read_mcp(call).await))
}

/// Asks the plugin from inside the daemon.
pub async fn read_mcp(call: Option<Result<NativeCall>>) -> ProviderRead {
    match call {
        Some(Ok(call)) => {
            let read = call.dispatch().await.and_then(|reply| call.servers(reply));
            ProviderRead::new(&call, read)
        }
        call => ProviderRead {
            asked: None,
            read: call.and_then(Result::err).map(Err),
        },
    }
}

impl NativeCall {
    pub fn question(&self) -> Question {
        (
            self.plugin_id.clone(),
            self.params.clone(),
            self.drift_key.clone(),
        )
    }

    pub async fn dispatch(&self) -> Result<Value> {
        crate::acp::mcp_rewrite::provider_call(&self.plugin_id, self.name, self.params.clone())
            .await
            .map_err(|error| self.failed(error))
    }

    /// [`PluginFailed`] because of `cause`.
    pub fn failed(&self, cause: anyhow::Error) -> anyhow::Error {
        cause
            .context(format!("plugin {}: {}", self.plugin_id, self.name))
            .context(PluginFailed {
                plugin: self.plugin_name.clone(),
            })
    }

    /// A serde error can quote the reply, so it is dropped.
    fn parse<T: serde::de::DeserializeOwned>(&self, reply: Value) -> Result<T> {
        serde_json::from_value(reply)
            .map_err(|_| self.failed(anyhow::anyhow!("the reply has the wrong shape")))
    }

    pub fn servers(&self, reply: Value) -> Result<NativeRead> {
        #[derive(Deserialize)]
        struct Reply {
            servers: BTreeMap<String, Value>,
            #[serde(default)]
            disabled: BTreeSet<String>,
            #[serde(default)]
            skipped: Vec<String>,
        }
        let reply: Reply = self.parse(reply)?;
        let mut read = read_standard_entries(reply.servers, &self.store);
        read.disabled_names = reply.disabled;
        read.skipped.extend(reply.skipped);
        read.store = self.drift_key.clone();
        Ok(read)
    }

    /// The valid sessions of `reply`, newest first, bound to the store aoe resolved.
    pub fn sessions(&self, reply: Value) -> Result<ImportableList> {
        #[derive(Deserialize)]
        struct Reply {
            sessions: Vec<Value>,
            #[serde(default)]
            truncated: bool,
        }
        #[derive(Deserialize)]
        struct Entry {
            id: String,
            cwd: String,
            title: Option<String>,
            updated_at: Option<String>,
        }
        let reply: Reply = self.parse(reply)?;
        let listed = reply.sessions.len();
        let mut sessions: Vec<_> = reply
            .sessions
            .into_iter()
            .filter_map(|entry| serde_json::from_value::<Entry>(entry).ok())
            .filter(|entry| {
                crate::session::capture::is_valid_session_id(&entry.id)
                    && Path::new(&entry.cwd).is_absolute()
            })
            .map(|entry| {
                let binding =
                    import_binding(&self.agent, &entry.id, self.store.clone(), &entry.cwd);
                let title = entry
                    .title
                    .map(|title| crate::session::claude_import::truncate_title(title.trim()))
                    .filter(|title| !title.is_empty());
                let updated_at = entry
                    .updated_at
                    .filter(|at| crate::time::Timestamp::parse_rfc3339(at).is_ok());
                ImportableSession {
                    conversation_binding: Some(binding),
                    ..ImportableSession::new(entry.id, entry.cwd, title, updated_at)
                }
            })
            .collect();
        if listed > 0 && sessions.is_empty() {
            let cause = anyhow::anyhow!("none of the {listed} sessions it listed are valid");
            return Err(self.failed(cause));
        }
        if sessions.len() < listed {
            tracing::warn!(
                target: "plugin.host",
                plugin = %self.plugin_id,
                dropped = listed - sessions.len(),
                "dropping invalid sessions from a provider reply"
            );
        }
        crate::session::import::sort_newest_first(&mut sessions);
        Ok(ImportableList {
            sessions,
            truncated: reply.truncated,
        })
    }
}

/// A plugin that owns Claude and answers both calls with one fixed reply.
#[cfg(any(test, debug_assertions))]
pub mod test_support {
    use super::*;
    use crate::acp::mcp_rewrite::{test_support::SlotGuard, McpRewriteContext, McpRewriter};
    use crate::session::mcp::project_mcp::ProjectMcpServer;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    pub struct FakeProvider {
        /// `None` fails the call.
        reply: Mutex<Option<Value>>,
        pub params: Mutex<Vec<Value>>,
        /// Runs during the next call.
        pub during_call: Mutex<Option<fn()>>,
    }

    impl FakeProvider {
        /// Installs a takeover of Claude that declares both calls.
        pub fn install() -> (Arc<Self>, SlotGuard, crate::plugin::TestRegistryGuard) {
            Self::install_for("claude")
        }

        pub(super) fn install_for(
            tool: &str,
        ) -> (Arc<Self>, SlotGuard, crate::plugin::TestRegistryGuard) {
            let manifest = toml::from_str(
                &r#"
id = "aoe.takeover"
name = "Takeover"
version = "1.0.0"
api_version = 39
capabilities = ["runtime.worker"]
[[agent_integrations]]
tool = "claude"
command = "claude"
[agent_integrations.launch]
[[provider_calls]]
name = "sessions.list_native"
[[provider_calls]]
name = "mcp.list_native"
"#
                .replace("claude", tool),
            )
            .unwrap();
            let registry =
                crate::plugin::install_test_registry(vec![crate::plugin::LoadedPlugin {
                    manifest,
                    enabled: true,
                    trust: aoe_plugin_api::TrustLevel::Community,
                    validation: crate::plugin::registry::ValidationState::Featured,
                    source: None,
                    dir: None,
                    manifest_hash: String::new(),
                    granted: true,
                }]);
            let provider = Arc::new(Self::default());
            crate::acp::mcp_rewrite::set_rewriter(Some(provider.clone()));
            (provider, SlotGuard::clear_on_drop(), registry)
        }

        pub fn answer(&self, reply: Option<Value>) {
            *self.reply.lock().unwrap() = reply;
        }
    }

    impl McpRewriter for FakeProvider {
        fn rewrite<'a>(
            &'a self,
            _: &'a McpRewriteContext,
            servers: Vec<ProjectMcpServer>,
        ) -> crate::acp::mcp_rewrite::RewriteFuture<'a> {
            Box::pin(std::future::ready(Ok(servers.into())))
        }
        fn provider_call<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value>> {
            self.params.lock().unwrap().push(params);
            if let Some(during_call) = self.during_call.lock().unwrap().take() {
                during_call();
            }
            let reply = self.reply.lock().unwrap().clone();
            Box::pin(std::future::ready(reply.context("no reply")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::FakeProvider;
    use super::*;
    use crate::session::mcp::mcp_model::{resolve_surface, McpSurfaceView};
    use crate::session::test_support::EnvGuard;
    use std::sync::Arc;

    async fn surface(cwd: &Path) -> McpSurfaceView {
        let read = read_mcp(surface_mcp_call("claude", None, Some(cwd))).await;
        let provider = read.if_current("claude", None, Some(cwd));
        resolve_surface("claude", None, cwd, None, provider.as_ref())
    }

    fn names(servers: &[crate::session::mcp::mcp_model::ResolvedMcpServer]) -> Vec<&str> {
        servers.iter().map(|s| s.def.name.as_str()).collect()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn provider_servers_replace_the_native_layer_and_a_failure_pauses_drift() {
        let home = tempfile::tempdir().unwrap();
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"])
            .and_set("HOME", home.path())
            .and_set("XDG_CONFIG_HOME", home.path().join(".config"));
        std::fs::write(
            home.path().join(".claude.json"),
            r#"{ "mcpServers": { "decoy": { "command": "d" } } }"#,
        )
        .unwrap();
        let (provider, _slot, _registry) = FakeProvider::install();
        let (fs, off) = (json!({ "command": "f" }), json!({ "command": "o" }));

        provider.answer(Some(
            json!({ "servers": { "fs": fs, "off": off }, "disabled": ["off"] }),
        ));
        let view = surface(home.path()).await;
        assert_eq!(names(&view.effective), ["fs"]);
        assert_eq!(view.effective[0].provenance.label(), "agent-native:claude");
        assert!(!view.drift_paused);

        // A failed call and an entry aoe cannot convert both leave the snapshot alone.
        for (reply, effective) in [
            (None, vec![]),
            (Some(json!({ "servers": [] })), vec![]),
            (
                Some(json!({ "servers": { "fs": fs, "off": { "type": "ws" } } })),
                vec!["fs"],
            ),
        ] {
            provider.answer(reply);
            let view = surface(home.path()).await;
            assert_eq!(names(&view.effective), effective);
            assert!(view.drift_paused && view.kept_on_removal.is_empty());
        }

        provider.answer(Some(json!({ "servers": {} })));
        assert_eq!(
            names(&surface(home.path()).await.kept_on_removal),
            ["fs", "off"]
        );

        // A daemon with no plugin host has nobody to ask, so aoe reads the store itself.
        crate::acp::mcp_rewrite::set_rewriter(Some(Arc::new(
            crate::plugin::mcp_rewrite::PluginMcpRewriter::new(None),
        )));
        assert_eq!(names(&surface(home.path()).await.effective), ["decoy"]);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_takeover_starts_its_own_drift_baseline() {
        let home = tempfile::tempdir().unwrap();
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"])
            .and_set("HOME", home.path())
            .and_set("XDG_CONFIG_HOME", home.path().join(".config"));
        std::fs::write(
            home.path().join(".claude.json"),
            r#"{ "mcpServers": { "fs": { "command": "f" }, "gone": { "command": "g" } } }"#,
        )
        .unwrap();
        let built_in = surface(home.path()).await.native_store;

        let (provider, slot, registry) = FakeProvider::install();
        provider.answer(Some(
            json!({ "servers": { "fs": { "command": "f", "args": ["-x"] } } }),
        ));
        let taken = surface(home.path()).await;
        assert_ne!(taken.native_store, built_in);
        assert!(taken.conflicts.is_empty() && taken.kept_on_removal.is_empty());

        drop((slot, registry));
        let back = surface(home.path()).await;
        assert_eq!(back.native_store, built_in);
        assert!(back.conflicts.is_empty() && back.kept_on_removal.is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_answer_for_another_store_is_not_used() {
        let home = tempfile::tempdir().unwrap();
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"])
            .and_set("HOME", home.path())
            .and_set("XDG_CONFIG_HOME", home.path().join(".config"));
        let (provider, _slot, registry) = FakeProvider::install();
        provider.answer(Some(json!({ "servers": {} })));
        let ask = || async { read_mcp(surface_mcp_call("claude", None, None)).await };

        let current = ask().await.if_current("claude", None, None);
        assert!(matches!(current, Some(Ok(_))));

        let read = ask().await;
        let moved = EnvGuard::unset(&[]).and_set("CLAUDE_CONFIG_DIR", home.path());
        let stale = read.if_current("claude", None, None);
        assert!(stale.unwrap().err().unwrap().is::<SettingsChanged>());
        drop(moved);

        // Asked again when the store moves during the call, so the answer is for the new one.
        provider.params.lock().unwrap().clear();
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let settled = read_mcp_settled(|| {
            let moved = asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 0;
            let store = home.path().join(if moved { "new" } else { "old" });
            let env = [("CLAUDE_CONFIG_DIR".to_string(), store.display().to_string())];
            let input = NativeInput {
                session_env: &env,
                ..Default::default()
            };
            std::future::ready(anyhow::Ok(((), mcp_call("claude", None, None, &input))))
        });
        let read = settled.await.unwrap().1;
        let params = std::mem::take(&mut *provider.params.lock().unwrap());
        assert_eq!(params.len(), 2);
        assert_eq!(read.asked.unwrap().1, params[1]);
        assert_ne!(params[0], params[1]);

        let read = ask().await;
        drop(registry);
        assert!(read.if_current("claude", None, None).is_none());
    }

    #[test]
    #[serial_test::serial]
    fn a_declaration_for_an_agent_with_no_known_store_is_ignored() {
        let home = tempfile::tempdir().unwrap();
        let _env = EnvGuard::unset(&[])
            .and_set("HOME", home.path())
            .and_set("XDG_CONFIG_HOME", home.path().join(".config"));
        let _provider = FakeProvider::install_for("omp");
        assert!(sessions_call("omp", "default").is_none());
        assert!(mcp_call("omp", None, None, &NativeInput::default()).is_none());
    }

    #[test]
    #[serial_test::serial]
    fn a_provider_is_told_the_store_the_launch_uses() {
        let home = tempfile::tempdir().unwrap();
        let _env = EnvGuard::unset(&["CLAUDE_CONFIG_DIR"])
            .and_set("HOME", home.path())
            .and_set("XDG_CONFIG_HOME", home.path().join(".config"));
        let _provider = FakeProvider::install();
        let env = |dir: &str| vec![("CLAUDE_CONFIG_DIR".to_string(), dir.to_string())];
        let default = home.path().join(".claude");
        for (session_env, config_override, dir, exported) in [
            (vec![], None, default.as_path(), false),
            (env("/env"), None, Path::new("/env"), true),
            (
                env("/pin"),
                Some(Path::new("/pin")),
                Path::new("/pin"),
                true,
            ),
            (
                vec![("HOME".to_string(), "/work".to_string())],
                None,
                Path::new("/work/.claude"),
                false,
            ),
            // An unexported pin hands over the home.
            (vec![], Some(home.path()), default.as_path(), false),
        ] {
            let input = NativeInput {
                session_env: &session_env,
                config_override,
                provider: None,
            };
            let call = mcp_call("claude-code", None, None, &input)
                .unwrap()
                .unwrap();
            let store = json!({ "dir": dir, "exported": exported });
            assert_eq!(
                call.params,
                json!({ "agent": "claude", "cwd": null, "store": store })
            );
        }
    }
}
