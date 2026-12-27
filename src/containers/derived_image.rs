//! The sandbox image with an agent plugin's layers on top, built on this host.

use std::collections::HashMap;
use std::io::{Read, Seek, Write};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use aoe_daemon_client::SandboxImageError;
use aoe_plugin_api::agent_integration::AgentSandboxLayer;
use tokio_util::sync::CancellationToken;

use super::error::{sanitize_stderr, DockerError, Result};
use super::image_pull;
use super::runtime::{ContainerRuntime, RuntimeKind};
use super::runtime_base::RuntimeBase;

/// The repository of [`pin_base`]'s tags.
const PINNED_BASE: &str = "localhost/aoe-sandbox-base";
const BUILD_TIMEOUT: Duration = Duration::from_secs(600);
/// The default sandbox image, 11 GB, took 3 minutes to save on a cloud disk.
const SAVE_TIMEOUT: Duration = Duration::from_secs(600);
/// Bounds what is read of one JSON file in a saved image.
const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;
/// How much build output reaches the log.
const LOGGED_OUTPUT_CHARS: usize = 4000;

/// The image a container is created from.
#[derive(Debug, PartialEq, Eq)]
pub struct LayeredImage {
    pub image: String,
    /// Why `image` is the base image although layers are declared.
    pub error: Option<SandboxImageError>,
}

/// What the next sandbox start does about an image with layers.
#[derive(Debug, PartialEq, Eq)]
pub enum LayeredImageStatus {
    /// The tag it uses.
    Built(String),
    /// The tag it builds.
    Missing(String),
    /// Why it uses the base image without a build.
    Refused(String),
}

/// Where images are found and built; the container runtime in production.
trait ImageBuilder {
    fn image_id(&self, image: &str) -> Result<String>;
    /// `Err` when the runtime gave no clear answer, which is not absence.
    fn exists_locally(&self, image: &str) -> Result<bool>;
    /// The base image stands in for a `LayerBuildFailed`; any other error ends the start.
    fn build(&self, tag: &str, base_id: &str, layers: &[AgentSandboxLayer]) -> Result<()>;
}

fn ensure_layered(
    builder: &impl ImageBuilder,
    base: &str,
    layers: &[AgentSandboxLayer],
    on_build: &dyn Fn(bool),
) -> Result<LayeredImage> {
    let base_id = builder.image_id(base)?;
    let tag = layered_tag(&base_id, layers);
    let error = if builder.exists_locally(&tag)? {
        None
    } else {
        on_build(true);
        let built = builder.build(&tag, &base_id, layers);
        on_build(false);
        match built {
            Ok(()) => None,
            Err(DockerError::LayerBuildFailed(error)) => Some(error),
            Err(error) => return Err(error),
        }
    };
    Ok(LayeredImage {
        image: if error.is_some() {
            base.to_owned()
        } else {
            tag
        },
        error,
    })
}

/// Keyed on the base image's ID, so a newer base under the same name builds again.
fn layered_tag(base_id: &str, layers: &[AgentSandboxLayer]) -> String {
    let short = |digest: &str| -> String {
        let hex = digest.trim();
        hex.strip_prefix("sha256:")
            .unwrap_or(hex)
            .chars()
            .take(12)
            .collect()
    };
    let hash = aoe_plugin_api::PluginManifest::hash_bytes(instructions(layers).as_bytes());
    format!("aoe-sandbox:{}-{}", short(base_id), short(&hash))
}

fn dockerfile(base: &str, layers: &[AgentSandboxLayer]) -> String {
    format!("FROM {base}\n{}", instructions(layers))
}

/// Safe to join because the manifest refuses control characters everywhere, and quotes and
/// backslashes in `env`.
fn instructions(layers: &[AgentSandboxLayer]) -> String {
    let mut out = String::new();
    for layer in layers {
        if !layer.env.is_empty() {
            out.push_str("ENV");
            for (key, value) in &layer.env {
                out.push_str(&format!(" {key}=\"{value}\""));
            }
            out.push('\n');
        }
        for argv in &layer.run {
            out.push_str(&format!("RUN {}\n", serde_json::json!(argv)));
        }
    }
    out
}

struct RuntimeBuilder<'a> {
    runtime: &'a ContainerRuntime,
    cancel: &'a CancellationToken,
}

impl ImageBuilder for RuntimeBuilder<'_> {
    fn image_id(&self, image: &str) -> Result<String> {
        inspect_image(
            &self.runtime.base,
            &["--format", "{{.Id}}"],
            image,
            self.cancel,
        )
    }

    fn exists_locally(&self, image: &str) -> Result<bool> {
        image_exists(&self.runtime.base, image, self.cancel)
    }

    /// Joins this process's running build of `tag`, or starts one.
    fn build(&self, tag: &str, base_id: &str, layers: &[AgentSandboxLayer]) -> Result<()> {
        let runtime = ContainerRuntime {
            base: self.runtime.base,
            kind: self.runtime.kind,
        };
        let (built, base_id) = (tag.to_owned(), base_id.to_owned());
        let layers = layers.to_vec();
        image_pull::join_with(self.runtime.build_key(tag), move |flight| {
            let builder = RuntimeBuilder {
                runtime: &runtime,
                cancel: flight.kill,
            };
            // Another build may have ended between the caller's check and this one's start.
            if builder.exists_locally(&built)? {
                return Ok(());
            }
            builder.run_build(&built, &base_id, &layers)
        })
        .wait(self.cancel)
    }
}

impl RuntimeBuilder<'_> {
    /// Docker's builder that sees this host's images, named after the current context. Another
    /// one the user selected may keep its own image store, without the pinned base.
    fn context_builder(&self) -> Option<String> {
        if self.runtime.kind != RuntimeKind::Docker {
            return None;
        }
        let base = self.runtime.base;
        let mut cmd = base.command();
        cmd.args(["context", "show"]);
        let output = base
            .probe_output_until_cancelled(&mut cmd, self.cancel)
            .ok()
            .filter(|output| output.status.success())?;
        let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (!name.is_empty()).then_some(name)
    }

    /// Podman's remote client, as on macOS, takes no `--cgroup-manager`.
    fn is_local_podman(&self) -> bool {
        if self.runtime.kind != RuntimeKind::Podman {
            return false;
        }
        let base = self.runtime.base;
        let mut cmd = base.command();
        cmd.args(["info", "--format", "{{.Host.ServiceIsRemote}}"]);
        base.probe_output_until_cancelled(&mut cmd, self.cancel)
            .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii() == b"false")
    }

    /// Why no layers are built on this base image. `Err` only when the start has to end.
    fn refusal(&self, base_id: &str) -> Result<Option<String>> {
        let has_onbuild = if self.runtime.kind == RuntimeKind::Podman {
            match self.saved_onbuild(base_id) {
                Err(error @ DockerError::Cancelled(_)) => return Err(error),
                answer => answer.map_err(|error| error.to_string()),
            }
        } else {
            let inspect = inspect_image(&self.runtime.base, &[], base_id, self.cancel)?;
            serde_json::from_str(&inspect)
                .ok()
                .and_then(|images: serde_json::Value| has_onbuild(images.get(0)?.get("Config")?))
                .ok_or_else(|| "unreadable image data".to_owned())
        };
        Ok(match has_onbuild {
            Ok(false) => None,
            Ok(true) => Some("the base image declares ONBUILD steps".to_owned()),
            Err(error) => Some(format!(
                "could not tell whether the base image declares ONBUILD steps: {error}"
            )),
        })
    }

    /// Podman reports ONBUILD steps nowhere but in the config of a saved image. An image ID
    /// names one config, so this process saves each base image once.
    fn saved_onbuild(&self, base_id: &str) -> Result<bool> {
        static KNOWN: LazyLock<Mutex<HashMap<String, bool>>> = LazyLock::new(Default::default);
        let known = || KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(answer) = known().get(base_id) {
            return Ok(*answer);
        }
        // Podman's own choice for large files; `/tmp` may be in memory. Without a name, the files
        // go away even if this process is killed.
        let dir = std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into());
        let archive = tempfile::tempfile_in(&dir)?;
        let mut stderr = tempfile::tempfile_in(&dir)?;
        let base = self.runtime.base;
        let mut cmd = base.command();
        // An OCI archive has no field for the steps.
        cmd.args(["save", "--format", "docker-archive", base_id])
            .stdin(std::process::Stdio::null())
            .stdout(archive.try_clone()?)
            .stderr(stderr.try_clone()?);
        tracing::info!(target: "containers.image", runtime = %base.name, base = %base_id, "saving the base image to read its ONBUILD steps");
        let status = crate::process::run_status_with_timeout_process_group(
            &mut cmd,
            SAVE_TIMEOUT,
            Some(self.cancel),
        )?;
        if self.cancel.is_cancelled() {
            return Err(DockerError::Cancelled(format!("save of {base_id}")));
        }
        let failed = |reason: String| {
            DockerError::IoError(std::io::Error::other(format!("podman save {reason}")))
        };
        let status = status.ok_or_else(|| failed("timed out".into()))?;
        if !status.success() {
            let mut output = Vec::new();
            stderr.rewind()?;
            stderr.read_to_end(&mut output)?;
            return Err(failed(format!("failed: {}", tail(&output))));
        }
        let answer = archived_config(archive)
            .as_ref()
            .and_then(|config| has_onbuild(config.get("config")?))
            .ok_or_else(|| failed("wrote no readable image config".into()))?;
        known().insert(base_id.to_owned(), answer);
        Ok(answer)
    }

    fn run_build(&self, tag: &str, base_id: &str, layers: &[AgentSandboxLayer]) -> Result<()> {
        if let Some(reason) = self.refusal(base_id)? {
            tracing::warn!(target: "containers.image", runtime = %self.runtime.base.name, %tag, base = %base_id, "sandbox image layers not built: {reason}");
            return Err(DockerError::LayerBuildFailed(
                SandboxImageError::BuildFailed,
            ));
        }
        let pinned = pin_base(&self.runtime.base, base_id, self.cancel)?;
        let base = self.runtime.base;
        // This host's I/O trouble, such as a full disk, says nothing about the runtime.
        let host_failure = |error: std::io::Error| {
            tracing::warn!(target: "containers.image", runtime = %base.name, %tag, %error, "could not run the sandbox image build");
            DockerError::LayerBuildFailed(SandboxImageError::BuildFailed)
        };
        let stdin = match dockerfile_stdin(&dockerfile(&pinned, layers)) {
            Ok(stdin) => stdin,
            Err(error) => return Err(host_failure(error)),
        };
        let mut cmd = base.command();
        // A rootless host without a systemd user session fails under Podman's default manager.
        if self.is_local_podman() {
            cmd.arg("--cgroup-manager=cgroupfs");
        }
        cmd.args(["build", "-t", tag, "-"]).stdin(stdin);
        if let Some(builder) = self.context_builder() {
            cmd.env("BUILDX_BUILDER", builder);
        }
        tracing::info!(target: "containers.image", runtime = %base.name, %tag, "building sandbox image layers");
        let output = match crate::process::run_until_cancelled_process_group(
            &mut cmd,
            BUILD_TIMEOUT,
            self.cancel,
        ) {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(DockerError::NotInstalled);
            }
            Err(error) => return Err(host_failure(error)),
        };
        if self.cancel.is_cancelled() {
            return Err(DockerError::Cancelled(format!("build of {tag}")));
        }
        let Some(output) = output else {
            tracing::warn!(target: "containers.image", runtime = %base.name, %tag, timeout_s = BUILD_TIMEOUT.as_secs(), "sandbox image build timed out; killed");
            return Err(DockerError::LayerBuildFailed(
                SandboxImageError::BuildTimedOut,
            ));
        };
        // A build can succeed without loading its image, with a non-default buildx builder.
        if output.status.success() && self.exists_locally(tag)? {
            return Ok(());
        }
        // The build's stderr carries the RUN steps' output, so only a probe can blame the runtime.
        let mut probe = base.command();
        probe.args(base.daemon_check_args);
        let probe_failure = match base.probe_output_until_cancelled(&mut probe, self.cancel) {
            Ok(probe) if probe.status.success() => None,
            Ok(probe) => Some(String::from_utf8_lossy(&probe.stderr).into_owned()),
            Err(error @ DockerError::Cancelled(_)) => return Err(error),
            Err(_) => Some(String::new()),
        };
        if let Some(probe) = probe_failure {
            return Err(build_abort(&base, &probe));
        }
        tracing::warn!(
            target: "containers.image",
            runtime = %base.name,
            %tag,
            status = %output.status,
            stdout = %tail(&output.stdout),
            stderr = %tail(&output.stderr),
            "sandbox image build failed"
        );
        Err(DockerError::LayerBuildFailed(
            SandboxImageError::BuildFailed,
        ))
    }
}

/// Tags the inspected base image by its ID, so a build uses that image even if the name it was
/// found by moves on meanwhile. BuildKit takes no image ID in `FROM`. The tag stays: Docker
/// deletes an image with its last tag, and a pull can take the user's tag at any moment.
fn pin_base(base: &RuntimeBase, id: &str, cancel: &CancellationToken) -> Result<String> {
    let hex = id.strip_prefix("sha256:").unwrap_or(id);
    // `localhost/` keeps both runtimes from looking for the name in a public registry.
    let name = format!("{PINNED_BASE}:{hex}");
    let mut cmd = base.command();
    cmd.args(["tag", id, &name]);
    let output = base.probe_output_until_cancelled(&mut cmd, cancel)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(image_probe_error(base, id, &stderr));
    }
    Ok(name)
}

/// A file, because the child must not wait on a pipe this thread fills.
fn dockerfile_stdin(dockerfile: &str) -> std::io::Result<std::fs::File> {
    let mut stdin = tempfile::tempfile()?;
    stdin.write_all(dockerfile.as_bytes())?;
    stdin.rewind()?;
    Ok(stdin)
}

/// `image inspect` with `args`; its stdout, or the reason there is none.
fn inspect_image(
    base: &RuntimeBase,
    args: &[&str],
    image: &str,
    cancel: &CancellationToken,
) -> Result<String> {
    let mut cmd = base.command();
    cmd.args(["image", "inspect"]).args(args).arg(image);
    let output = base.probe_output_until_cancelled(&mut cmd, cancel)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(image_probe_error(base, image, &stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Whether a build on the image with this container config would run ONBUILD steps of its own.
/// `None` when that can't tell.
fn has_onbuild(config: &serde_json::Value) -> Option<bool> {
    use serde_json::Value;
    // An empty list may be omitted or null.
    match config.as_object()?.get("OnBuild") {
        None | Some(Value::Null) => Some(false),
        Some(Value::Array(steps)) => Some(!steps.is_empty()),
        Some(_) => None,
    }
}

/// The image config in a `docker-archive`. Its `manifest.json` names it, and comes last.
fn archived_config(mut archive: std::fs::File) -> Option<serde_json::Value> {
    let mut json = |name: &str| -> Option<serde_json::Value> {
        archive.rewind().ok()?;
        let mut archive = tar::Archive::new(&archive);
        let entry = archive.entries_with_seek().ok()?.find_map(|entry| {
            let entry = entry.ok()?;
            (entry.path_bytes() == name.as_bytes()).then_some(entry)
        })?;
        serde_json::from_reader(entry.take(MAX_CONFIG_BYTES)).ok()
    };
    let manifest = json("manifest.json")?;
    json(manifest.get(0)?.get("Config")?.as_str()?)
}

/// `Ok(false)` only when the runtime says it has no such image.
fn image_exists(base: &RuntimeBase, image: &str, cancel: &CancellationToken) -> Result<bool> {
    match inspect_image(base, &[], image, cancel) {
        Ok(_) => Ok(true),
        Err(DockerError::ImageNotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

fn image_probe_error(base: &RuntimeBase, image: &str, stderr: &str) -> DockerError {
    let lower = stderr.to_lowercase();
    // Docker's wording, then Podman's.
    let absent = ["no such image", "image not known"]
        .iter()
        .any(|marker| lower.contains(marker));
    match base.classify_probe_failure(stderr) {
        Err(DockerError::InspectFailed(_)) if absent => {
            DockerError::ImageNotFound(image.to_owned())
        }
        Err(error) => error,
        Ok(_) => DockerError::ImageNotFound(image.to_owned()),
    }
}

/// The error of a build whose runtime no longer answers, from the failed daemon check.
fn build_abort(base: &RuntimeBase, probe_stderr: &str) -> DockerError {
    base.pull_socket_error(probe_stderr)
        .unwrap_or(DockerError::DaemonNotRunning)
}

fn tail(output: &[u8]) -> String {
    let text = sanitize_stderr(&String::from_utf8_lossy(output));
    let skip = text.chars().count().saturating_sub(LOGGED_OUTPUT_CHARS);
    text.chars().skip(skip).collect()
}

impl ContainerRuntime {
    /// `base` with `layers` on top, built when this host has no such image yet. A failed
    /// build gives `base` and the reason; a cancel or an unusable runtime is an error.
    /// `on_build` hears when a build starts, or is joined, and when it ends.
    pub fn ensure_layered_image(
        &self,
        base: &str,
        layers: &[AgentSandboxLayer],
        cancel: &CancellationToken,
        on_build: &dyn Fn(bool),
    ) -> Result<LayeredImage> {
        let on_base = |error| LayeredImage {
            image: base.to_owned(),
            error,
        };
        if layers.is_empty() {
            return Ok(on_base(None));
        }
        if self.kind == RuntimeKind::AppleContainer {
            tracing::warn!(target: "containers.image", image = %base, "Apple Container cannot build sandbox image layers; using the base image");
            return Ok(on_base(Some(SandboxImageError::UnsupportedRuntime)));
        }
        ensure_layered(
            &RuntimeBuilder {
                runtime: self,
                cancel,
            },
            base,
            layers,
            on_build,
        )
    }

    /// The image [`Self::ensure_image`] would use from this host alone. Pulls nothing.
    pub fn local_image(&self, image: &str, automatic: bool) -> Result<String> {
        let cancel = CancellationToken::new();
        super::sandbox_image::local_sandbox_image(image, automatic, |image| {
            image_exists(&self.base, image, &cancel)
        })
    }

    /// What [`Self::ensure_layered_image`] would do with `base` and `layers`. Builds and tags
    /// nothing.
    pub fn layered_image_status(
        &self,
        base: &str,
        layers: &[AgentSandboxLayer],
    ) -> Result<LayeredImageStatus> {
        if self.kind == RuntimeKind::AppleContainer {
            return Ok(LayeredImageStatus::Refused(
                "Apple Container can't build image layers".to_owned(),
            ));
        }
        let builder = RuntimeBuilder {
            runtime: self,
            cancel: &CancellationToken::new(),
        };
        let base_id = builder.image_id(base)?;
        let tag = layered_tag(&base_id, layers);
        Ok(if builder.exists_locally(&tag)? {
            LayeredImageStatus::Built(tag)
        } else if let Some(reason) = builder.refusal(&base_id)? {
            LayeredImageStatus::Refused(reason)
        } else {
            LayeredImageStatus::Missing(tag)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Fake {
        outcome: fn() -> Result<()>,
        built: RefCell<Vec<String>>,
    }

    impl ImageBuilder for Fake {
        fn image_id(&self, _: &str) -> Result<String> {
            Ok("sha256:0123456789abcdef".into())
        }
        fn exists_locally(&self, image: &str) -> Result<bool> {
            Ok(self.built.borrow().iter().any(|tag| tag == image))
        }
        fn build(&self, tag: &str, _: &str, _: &[AgentSandboxLayer]) -> Result<()> {
            assert!(!self.exists_locally(tag)?, "built twice");
            (self.outcome)()?;
            self.built.borrow_mut().push(tag.to_owned());
            Ok(())
        }
    }

    fn fake(outcome: fn() -> Result<()>) -> Fake {
        Fake {
            outcome,
            built: RefCell::default(),
        }
    }

    fn layers() -> Vec<AgentSandboxLayer> {
        vec![AgentSandboxLayer {
            run: vec![vec!["sh".into(), "-c".into(), "echo \"a\" \\ $B".into()]],
            env: [("PATH".into(), "/opt/bin:${PATH}".into())].into(),
        }]
    }

    #[test]
    fn a_built_image_is_reused_without_reporting_a_build() {
        let builder = fake(|| Ok(()));
        let reported = RefCell::new(Vec::new());
        let ensure = || {
            ensure_layered(&builder, "base", &layers(), &|building| {
                reported.borrow_mut().push(building)
            })
            .unwrap()
        };
        let first = ensure();
        assert!(first.image.starts_with("aoe-sandbox:0123456789ab-"));
        assert_eq!(ensure(), first);
        assert_eq!(*reported.borrow(), [true, false]);
    }

    #[test]
    fn only_a_failed_build_falls_back_to_the_base_image() {
        let failed = fake(|| {
            Err(DockerError::LayerBuildFailed(
                SandboxImageError::BuildFailed,
            ))
        });
        assert_eq!(
            ensure_layered(&failed, "base", &layers(), &|_| {}).unwrap(),
            LayeredImage {
                image: "base".into(),
                error: Some(SandboxImageError::BuildFailed),
            }
        );
        let cancelled = fake(|| Err(DockerError::Cancelled("build".into())));
        assert!(ensure_layered(&cancelled, "base", &layers(), &|_| {}).is_err());
        let docker = RuntimeBase::DOCKER;
        assert!(matches!(
            build_abort(&docker, ""),
            DockerError::DaemonNotRunning
        ));
        let denied = "permission denied while trying to connect to the Docker daemon socket";
        assert!(matches!(
            build_abort(&docker, denied),
            DockerError::PermissionDenied
        ));
    }

    /// A `docker` in `root` that logs its calls. A build ends once `go` exists, and fails if
    /// `fail` does. The base image has an ONBUILD step if `onbuild` exists.
    #[cfg(unix)]
    fn fake_docker(root: &std::path::Path) -> crate::session::test_support::EnvGuard {
        use std::os::unix::fs::PermissionsExt;
        let docker = root.join("docker");
        let script = r#"#!/bin/sh
cd "${0%/*}"
echo "$*" >> log
case "$*" in
    "image inspect aoe-sandbox:"*) [ -e built ] || { echo "Error: No such image" >&2; exit 1; } ;;
    "image inspect --format"*) echo sha256:0123456789abcdef ;;
    "image inspect"*) [ -e onbuild ] && steps='"RUN x"'; echo "[{\"Config\":{\"OnBuild\":[$steps]}}]" ;;
    save*) echo junk; [ ! -e fail ] || { echo "no space" >&2; exit 1; } ;;
    build*) cat >> log; while [ ! -e go ]; do sleep 0.05; done; [ ! -e fail ] && touch built ;;
esac
"#;
        std::fs::write(&docker, script).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::session::test_support::path_prepended(root)
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_failed_build_removes_no_image_or_tag() {
        let root = tempfile::tempdir().unwrap();
        let _path = fake_docker(root.path());
        for file in ["go", "fail"] {
            std::fs::write(root.path().join(file), "").unwrap();
        }
        let started = ContainerRuntime::docker()
            .ensure_layered_image("base", &layers(), &CancellationToken::new(), &|_| {})
            .unwrap();
        assert_eq!(started.error, Some(SandboxImageError::BuildFailed));
        let log = std::fs::read_to_string(root.path().join("log")).unwrap();
        assert!(log.contains("build -t"), "{log}");
        for removal in ["rmi", "untag", " rm ", "prune"] {
            assert!(!log.contains(removal), "{removal}: {log}");
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn the_status_and_the_start_refuse_the_same_base_image() {
        let root = tempfile::tempdir().unwrap();
        let _path = fake_docker(root.path());
        let docker = ContainerRuntime::docker();
        let status = || docker.layered_image_status("base", &layers()).unwrap();
        assert!(matches!(status(), LayeredImageStatus::Missing(_)));
        std::fs::write(root.path().join("onbuild"), "").unwrap();
        assert!(matches!(status(), LayeredImageStatus::Refused(_)));
        let started = docker
            .ensure_layered_image("base", &layers(), &CancellationToken::new(), &|_| {})
            .unwrap();
        assert_eq!(started.error, Some(SandboxImageError::BuildFailed));
        let log = std::fs::read_to_string(root.path().join("log")).unwrap();
        assert!(!log.contains("tag ") && !log.contains("build"), "{log}");
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn concurrent_starts_share_one_build_on_the_inspected_image() {
        let root = tempfile::tempdir().unwrap();
        let _path = fake_docker(root.path());

        let start = || {
            std::thread::spawn(|| {
                ContainerRuntime::docker().ensure_layered_image(
                    "base:latest",
                    &layers(),
                    &CancellationToken::new(),
                    &|_| {},
                )
            })
        };
        let starts = [start(), start()];
        let key = ContainerRuntime::docker()
            .build_key(&layered_tag("sha256:0123456789abcdef", &layers()));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while image_pull::waiters_for_test(&key) < 2 {
            assert!(std::time::Instant::now() < deadline, "no shared build");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::write(root.path().join("go"), "").unwrap();
        for start in starts {
            assert_eq!(start.join().unwrap().unwrap().error, None);
        }
        let log = std::fs::read_to_string(root.path().join("log")).unwrap();
        let pinned = "localhost/aoe-sandbox-base:0123456789abcdef";
        assert!(
            log.contains(&format!("tag sha256:0123456789abcdef {pinned}\n")),
            "{log}"
        );
        assert_eq!(log.matches("build -t").count(), 1, "{log}");
        assert!(log.contains(&format!("FROM {pinned}\n")), "{log}");
    }

    #[test]
    fn a_missing_image_is_told_apart_from_a_failed_inspect() {
        for (base, stderr) in [
            (RuntimeBase::DOCKER, "Error: No such image: base"),
            (RuntimeBase::PODMAN, "Error: base: image not known"),
        ] {
            assert!(
                matches!(
                    image_probe_error(&base, "base", stderr),
                    DockerError::ImageNotFound(_)
                ),
                "{stderr}"
            );
        }
        assert!(matches!(
            image_probe_error(&RuntimeBase::DOCKER, "base", "Error: i/o timeout"),
            DockerError::InspectFailed(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_podman_base_image_that_cannot_be_read_gets_no_layers() {
        let root = tempfile::tempdir().unwrap();
        let _path = fake_docker(root.path());
        std::fs::rename(root.path().join("docker"), root.path().join("podman")).unwrap();
        let podman = ContainerRuntime::podman();
        // The fake's `save` writes no archive, and fails once `fail` exists.
        for reason in ["no readable image config", "save failed: no space"] {
            let status = podman.layered_image_status("base", &layers()).unwrap();
            assert!(
                matches!(&status, LayeredImageStatus::Refused(why) if why.contains(reason)),
                "{status:?}"
            );
            let started = podman
                .ensure_layered_image("base", &layers(), &CancellationToken::new(), &|_| {})
                .unwrap();
            assert_eq!(started.error, Some(SandboxImageError::BuildFailed));
            std::fs::write(root.path().join("fail"), "").unwrap();
        }
        let log = std::fs::read_to_string(root.path().join("log")).unwrap();
        assert!(!log.contains("tag ") && !log.contains("build"), "{log}");
    }

    #[test]
    fn arguments_stay_inside_one_exec_form_instruction() {
        assert_eq!(
            dockerfile("base", &layers()),
            "FROM base\nENV PATH=\"/opt/bin:${PATH}\"\nRUN [\"sh\",\"-c\",\"echo \\\"a\\\" \\\\ $B\"]\n"
        );
    }
}
