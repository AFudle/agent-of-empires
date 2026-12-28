//! Follows the symlinks on the way to a sandbox store, and refuses one a sandbox can redirect.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

use super::config::container_config::{planned_workspace_mounts, sandbox_store_dirs};
use super::{Instance, MAX_SYMLINK_HOPS};
use crate::containers::VolumeMount;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{} is a symlink, and a sandboxed Session can write to {}, which it is in or leads to. \
     Nothing was deleted. Make {} a real folder, then try again.",
    .link.display(), .folder.display(), .link.display()
)]
pub struct SandboxStoreLinked {
    pub link: PathBuf,
    pub folder: PathBuf,
}

/// Both paths are free of symlinks, except `path`'s last component.
struct Link {
    path: PathBuf,
    target: PathBuf,
}

/// Resolves `path` from `at`, which holds no symlink, and records each link it follows.
/// Components that do not exist are kept.
fn resolve(mut at: PathBuf, path: &Path, links: &mut Vec<Link>) -> Result<PathBuf> {
    for component in path.components() {
        match component {
            Component::RootDir => at = PathBuf::from("/"),
            Component::ParentDir => {
                at.pop();
            }
            Component::Normal(name) => {
                let next = at.join(name);
                match std::fs::read_link(&next) {
                    Ok(target) => {
                        anyhow::ensure!(
                            links.len() < MAX_SYMLINK_HOPS,
                            "too many symlinks on the way to {}",
                            next.display()
                        );
                        let index = links.len();
                        links.push(Link {
                            path: next,
                            target: PathBuf::new(),
                        });
                        at = resolve(at, &target, links)?;
                        links[index].target.clone_from(&at);
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::InvalidInput
                                | ErrorKind::NotFound
                                | ErrorKind::NotADirectory
                        ) =>
                    {
                        at = next;
                    }
                    Err(error) => {
                        return Err(error).with_context(|| format!("reading {}", next.display()))
                    }
                }
            }
            Component::CurDir | Component::Prefix(_) => {}
        }
    }
    Ok(at)
}

/// What the project and `extra_volumes` of a session mount in its sandbox.
pub(crate) fn planned_mounts(
    project_path: &str,
    workspace: Option<&super::WorkspaceInfo>,
    extra_volumes: &[String],
) -> Result<Vec<VolumeMount>> {
    let (mut mounts, _) = planned_workspace_mounts(project_path, workspace, &[])?;
    mounts.extend(
        crate::migrations::v033_isolate_sandbox_content::extra_volume_mounts(extra_volumes),
    );
    Ok(mounts)
}

/// Refuses a symlink on the way to `paths` that is in, or leads to, a folder mounted writable in
/// a sandboxed session. `own` lists the mounts of a session that may not be stored yet.
pub(crate) fn ensure_safe_links(
    paths: &[PathBuf],
    own: impl FnOnce() -> Result<Vec<VolumeMount>>,
) -> Result<()> {
    let mut links = Vec::new();
    for path in paths {
        let mut found = Vec::new();
        resolve(PathBuf::from("/"), path, &mut found)?;
        links.append(&mut found);
    }
    if links.is_empty() {
        return Ok(());
    }
    let mut mounts = own()?;
    mounts.extend(
        crate::migrations::v033_isolate_sandbox_content::sandbox_mounts(&super::get_app_dir()?)?,
    );
    let read_only_holds = crate::containers::get_container_runtime().supports_read_only_volumes();
    for mount in mounts {
        if mount.read_only && read_only_holds {
            continue;
        }
        let source = PathBuf::from(mount.host_path);
        let folder = resolve(PathBuf::from("/"), &source, &mut Vec::new()).unwrap_or(source);
        if let Some(link) = links.iter().find(|link| {
            link.target.starts_with(&folder)
                || link
                    .path
                    .parent()
                    .is_some_and(|dir| dir.starts_with(&folder))
        }) {
            return Err(SandboxStoreLinked {
                link: link.path.clone(),
                folder,
            }
            .into());
        }
    }
    Ok(())
}

/// [`ensure_safe_links`] for every store a launch of `tool` fills.
pub(crate) fn ensure_safe_agent_stores(
    tool: &str,
    command: Option<&str>,
    session: &super::config::SessionConfig,
    instance_id: &str,
    own: impl FnOnce() -> Result<Vec<VolumeMount>>,
) -> Result<()> {
    let Some(agent) = super::config::container_config::resolve_active_agent(tool, command, session)
    else {
        return Ok(());
    };
    let home = dirs::home_dir().context("Could not find home directory")?;
    let declared = session.agent_config_dir_for(tool, &home);
    let stores = sandbox_store_dirs(agent.name, &home, declared.as_deref(), instance_id)?;
    ensure_safe_links(&stores, own)
}

/// [`ensure_safe_agent_stores`] for `instance`; a session without a sandbox has none.
pub(crate) fn ensure_safe_instance_stores(
    instance: &Instance,
    config: &super::config::Config,
) -> Result<()> {
    if !instance.is_sandboxed() {
        return Ok(());
    }
    ensure_safe_agent_stores(
        &instance.tool,
        Some(&instance.get_tool_command()),
        &config.session,
        &instance.id,
        || {
            planned_mounts(
                &instance.project_path,
                instance.workspace_info.as_ref(),
                &config.sandbox.extra_volumes,
            )
        },
    )
}

/// Refuses a file whose folder below `store` is reached through a symlink: a sandbox writes there.
pub(crate) fn ensure_real_parent(store: &Path, file: &Path) -> Result<()> {
    let linked = file
        .ancestors()
        .skip(1)
        .take_while(|dir| *dir != store && dir.starts_with(store))
        .find(|dir| dir.is_symlink());
    match linked {
        Some(link) => anyhow::bail!("{} is a symlink inside a sandbox store", link.display()),
        None => Ok(()),
    }
}
