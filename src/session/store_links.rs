//! Follows the symlinks on the way to a sandbox store, and refuses one a sandbox can redirect.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

use super::config::container_config::{planned_workspace_mounts, sandbox_store_dirs};
use super::{Instance, MAX_SYMLINK_HOPS};
use crate::containers::VolumeMount;
use crate::migrations::v033_isolate_sandbox_content::{
    sandbox_mounts, trashed_container_runs, MountOwner,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{} {}", .0.problem(), .0.fix())]
pub struct SandboxStoreLinked(pub LinkedStore);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedStore {
    pub link: PathBuf,
    /// Where `link` leads.
    pub target: PathBuf,
    pub folder: PathBuf,
    /// Whether `link` is itself in `folder`, not only its target.
    pub link_in_folder: bool,
    /// The session that can write to `folder`, quoted; `None` is the one being started.
    pub session: Option<String>,
    /// The container that still runs when that session is in the trash.
    pub trashed_container: Option<String>,
}

impl LinkedStore {
    pub fn problem(&self) -> String {
        let session = match &self.session {
            Some(name) => format!("the sandboxed Session {name}"),
            None => "this Session".to_string(),
        };
        format!(
            "{} is a symlink, and {session} can change {}, {}. Nothing was deleted.",
            self.link.display(),
            self.folder.display(),
            if self.link_in_folder {
                "the folder it is in"
            } else {
                "the folder it points into"
            }
        )
    }

    pub fn fix(&self) -> String {
        if let Some(container) = &self.trashed_container {
            return format!(
                "Make sure that the container {container} is stopped in the runtime it was \
                 created with and that this runtime answers, then try again."
            );
        }
        let (link, folder) = (self.link.display(), self.folder.display());
        // A real folder does not help where the sandbox can write around it.
        if self.link_in_folder {
            let session = match self.session {
                Some(_) => "Move that Session to the trash",
                None => {
                    "Move this Session to the trash if it is in your list and start one on another \
                     folder"
                }
            };
            return format!(
                "{session}, or take {folder} out of extra_volumes if it is there, then try again."
            );
        }
        format!(
            "Stop this agent's sandboxed Sessions, make {link} a real folder and move the files \
             of {} into it (symlinks to single files are fine), then try again. An empty folder \
             would start the Sessions without their conversations.",
            self.target.display()
        )
    }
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

/// The host folders a session's sandbox mounts, after an `extra_volumes` entry has replaced
/// another mount at its container path.
pub(crate) fn planned_mounts(
    project_path: &str,
    workspace: Option<&super::WorkspaceInfo>,
    extra_volumes: &[String],
) -> Result<Vec<VolumeMount>> {
    let (mounts, _) = planned_workspace_mounts(project_path, workspace, extra_volumes)?;
    Ok(mounts.into_iter().filter_map(host_mount).collect())
}

/// `mount` with an absolute source, or `None` for a named volume.
pub(crate) fn host_mount(mut mount: VolumeMount) -> Option<VolumeMount> {
    let source = crate::migrations::v033_isolate_sandbox_content::host_source(&mount.host_path)?;
    mount.host_path = source.to_string_lossy().into_owned();
    Some(mount)
}

/// Whether `path` is `folder` or below it. Compares folder identity too, because a filesystem
/// that ignores case gives one folder many spellings.
fn is_within(path: &Path, folder: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let identity = |path: &Path| std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
    path.starts_with(folder)
        || identity(folder)
            .is_some_and(|folder| path.ancestors().any(|dir| identity(dir) == Some(folder)))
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
    let mut mounts: Vec<_> = own()?.into_iter().map(|mount| (None, mount)).collect();
    mounts.extend(sandbox_mounts(&super::get_app_dir()?)?);
    let read_only_holds = crate::containers::get_container_runtime().supports_read_only_volumes();
    for (owner, mount) in mounts {
        if mount.read_only && read_only_holds {
            continue;
        }
        let source = PathBuf::from(mount.host_path);
        let folder = resolve(PathBuf::from("/"), &source, &mut Vec::new()).unwrap_or(source);
        let holds = |link: &Link| {
            link.path
                .parent()
                .is_some_and(|dir| is_within(dir, &folder))
        };
        if let Some(link) = links
            .iter()
            .find(|link| is_within(&link.target, &folder) || holds(link))
        {
            // Asked only here: a runtime call for each trashed session would slow every launch.
            let trashed = owner.as_ref().and_then(|owner| owner.trashed.as_ref());
            if trashed.is_some_and(|row| !trashed_container_runs(row)) {
                continue;
            }
            return Err(SandboxStoreLinked(LinkedStore {
                link: link.path.clone(),
                target: link.target.clone(),
                link_in_folder: holds(link),
                folder,
                trashed_container: owner.as_ref().and_then(MountOwner::trashed_container),
                session: owner.map(|owner| owner.name),
            })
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

/// Refuses with [`SandboxStoreLinked`] when a launch of `instance`, with the settings on disk,
/// would. For a caller about to stop something it means to launch again: `instance` is the
/// session as that launch sees it.
pub fn ensure_safe_relaunch(instance: &Instance) -> Result<()> {
    if !instance.is_sandboxed() {
        return Ok(());
    }
    let config = super::config::profile_config::resolve_config(&instance.effective_profile())?;
    ensure_safe_instance_stores(instance, &config)
}
