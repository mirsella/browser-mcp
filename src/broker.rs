use std::{
    cmp::Ordering as CmpOrdering,
    fs::{self, File, OpenOptions},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::ffi::OsStrExt,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use super::{
    BrowserProxy, Cli, Config, MAX_SESSION_ID_BYTES, ProcessMode, browser_tool,
    persistence::OwnershipPersistence, validate_config,
};
use anyhow::{Context, Result, anyhow, bail};
use futures_util::FutureExt;
use rmcp::{
    RoleClient, ServerHandler, ServiceExt,
    model::{
        CacheScope, CallToolRequest, CallToolRequestParams, CallToolResponse, CallToolResult,
        CancelledNotificationParam, ClientRequest, ContentBlock, Implementation, ListToolsRequest,
        ListToolsResult, PaginatedRequestParams, RequestMetaObject, ResultType, ServerCapabilities,
        ServerConfig, ServerResult, Tool, ToolAnnotations,
    },
    service::{PeerRequestOptions, RequestContext, RunningService, ServiceError},
};
use semver::Version;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{Mutex, Notify, watch},
    task::JoinSet,
    time::{Instant, interval, sleep, sleep_until, timeout},
};
use tracing::{Instrument, info, warn};
use xxhash_rust::xxh3::xxh3_64;

const STATE_FILE: &str = "opencode-browser-mcp.state.json";
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const BROKER_START_TIMEOUT: Duration = Duration::from_secs(30);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const MANAGED_IDLE_GRACE: Duration = Duration::from_secs(2);
/// How long a broker started by an upgrade keeps the browser without adapters.
/// Adapters up to 2.1.13 rejoin only on their next request. Matches the default
/// idle cleanup of session pages.
const UPGRADE_GRACE: Duration = Duration::from_secs(30 * 60);
const REJOIN_INTERVAL: Duration = Duration::from_secs(1);
const REJOIN_BACKOFF: Duration = Duration::from_secs(60);
const RELEASE_CONTROL_TIMEOUT: Duration = Duration::from_secs(3900);
const HANDSHAKE_MAGIC: &[u8] = b"opencode-browser-mcp\0v5\n";
const MANAGED_CONFIG_ENV: &str = "OPENCODE_BROWSER_INTERNAL_CONFIG";
const CONNECT_HANDSHAKE: u8 = 0;
const RELEASE_HANDSHAKE: u8 = 1;
const CODEX_RELEASE_HANDSHAKE: u8 = 5;
const VERSIONED_CONNECT_HANDSHAKE: u8 = 4;
const WORKSPACE_CONNECT_HANDSHAKE: u8 = 6;
const ACCEPTED_RESPONSE: u8 = 1;
const CONFIG_MISMATCH_RESPONSE: u8 = 2;
const RESTARTING_RESPONSE: u8 = 3;
const WORKSPACE_REJECTED_RESPONSE: u8 = 4;
const CONFIG_MISMATCH: &str = "browser configuration does not match the running managed broker";
const MAX_VERSION_BYTES: usize = 256;
const MAX_WORKSPACE_BYTES: usize = 4096;
const MAX_CONFIG_BYTES: usize = 16 * 1024;
/// Package version with the build stamp as SemVer build metadata. Older
/// brokers ignore the metadata; newer ones use it to replace an equal-version
/// broker running an older build.
static PACKAGE_VERSION: LazyLock<Version> = LazyLock::new(|| {
    let mut version =
        Version::parse(env!("CARGO_PKG_VERSION")).expect("package version must be valid SemVer");
    version.build = semver::BuildMetadata::new(env!("BROWSER_MCP_BUILD"))
        .expect("build stamp must be valid SemVer metadata");
    version
});

/// Whether an adapter should replace the running broker: a higher version, or
/// the same version from a later build. Missing stamps count as oldest, so two
/// binaries never take turns restarting the broker.
fn supersedes(adapter: &Version, broker: &Version) -> bool {
    let stamp = |version: &Version| version.build.as_str().parse::<u64>().unwrap_or(0);
    match adapter.cmp_precedence(broker) {
        CmpOrdering::Greater => true,
        CmpOrdering::Equal => stamp(adapter) > stamp(broker),
        CmpOrdering::Less => false,
    }
}

// Argument-based routing for older OpenCode plugins; current ones send `_meta`.
pub(super) const SESSION_KEY: &str = "__opencode_session_id";
pub(super) const CODEX_SESSION_KEY: &str = "__codex_session_id";
const SESSION_META_KEY: &str = "ai.opencode/sessionID";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SessionClient {
    OpenCode,
    Codex,
}

impl SessionClient {
    fn prefix(self) -> &'static str {
        match self {
            Self::OpenCode => "opencode:",
            Self::Codex => "codex:",
        }
    }

    pub(super) fn validate_id(self, id: &str) -> Result<()> {
        if id.is_empty() || id.len() > MAX_SESSION_ID_BYTES - self.prefix().len() {
            bail!("invalid browser session identifier");
        }
        Ok(())
    }

    fn owner_id(self, id: &str) -> Result<String> {
        self.validate_id(id)?;
        Ok(format!("{}{id}", self.prefix()))
    }
}

pub(super) async fn run(cli: Cli) -> Result<()> {
    let Cli {
        direct_tools,
        profile_override,
        mut config,
        command,
    } = cli;
    match command {
        Some(ProcessMode::Doctor) => doctor(config, profile_override),
        Some(ProcessMode::BrowserStderr { .. }) => {
            bail!("browser stderr writer must run outside the broker runtime")
        }
        Some(ProcessMode::ManagedBroker { upgrade }) => {
            let encoded = std::env::var(MANAGED_CONFIG_ENV)
                .context("managed browser broker configuration is missing")?;
            let mut config: Config = serde_json::from_str(&encoded)
                .context("managed browser broker configuration is invalid")?;
            let launch_dir =
                std::env::current_dir().context("cannot resolve broker launch directory")?;
            resolve_secrets_file(&mut config, &launch_dir)?;
            std::env::set_current_dir("/")
                .context("failed to release the broker working directory")?;
            validate_config(&config)?;
            let paths = RuntimePaths::new(&config)?;
            paths.prepare_parent()?;
            run_managed_broker(Arc::new(config), paths, upgrade).await
        }
        Some(ProcessMode::ReleaseSession { session_id }) => {
            config.resolve(profile_override).await?;
            let paths = RuntimePaths::new(&config)?;
            release_session(&paths, &config, &session_id).await
        }
        Some(ProcessMode::CodexHook) => super::codex::run(config, profile_override).await,
        None => {
            config.resolve(profile_override).await?;
            validate_config(&config)?;
            let paths = RuntimePaths::new(&config)?;
            bridge(paths, direct_tools, config).await
        }
    }
}

fn doctor(mut config: Config, profile_override: Option<PathBuf>) -> Result<()> {
    let mut healthy = true;
    for (label, path) in [
        ("browser", &config.browser_executable),
        ("worker launcher", &config.downstream_command),
    ] {
        match super::resolve_executable(path, label) {
            Ok(path) => println!("ok {label}: {}", path.display()),
            Err(error) => {
                healthy = false;
                println!("fail {label}: {error}");
            }
        }
    }
    config.profile = super::canonicalize_path(&profile_override.unwrap_or_else(|| {
        super::browser_profile(&super::config_home(), &config.browser_executable)
    }))?;
    let paths = RuntimePaths::new(&config)?;
    println!("profile: {}", config.profile.display());
    match super::live_chromium_profile_owner(&config.profile) {
        Some(pid) => println!("profile owner: live local process {pid}; do not remove its lock"),
        None => println!("profile owner: no verified live local Chromium owner"),
    }
    let state = config.profile.join(STATE_FILE);
    if state.exists() {
        match super::persistence::OwnershipPersistence::open(state) {
            Ok(_) => println!("ownership state: private and readable"),
            Err(error) => {
                healthy = false;
                println!("fail ownership state: {error}");
            }
        }
    } else {
        println!("ownership state: absent");
    }
    println!(
        "broker socket: {} ({})",
        paths.socket.display(),
        if paths.socket.exists() {
            "present; not contacted"
        } else {
            "absent"
        }
    );
    println!(
        "display: {}",
        if config.headless {
            "headless"
        } else if std::env::var_os("DISPLAY").is_some()
            || std::env::var_os("WAYLAND_DISPLAY").is_some()
        {
            "configured"
        } else {
            "not in environment; broker may recover desktop environment"
        }
    );
    println!(
        "logs: {}",
        super::logging::location(&config.profile, "broker")?.display()
    );
    if let Err(error) = super::privacy::Secrets::load(config.secrets_file.as_deref()) {
        healthy = false;
        println!("fail secrets configuration: {error}");
    }
    if config.recording
        && let Err(error) = super::resolve_executable(
            config.ffmpeg.as_deref().unwrap_or(Path::new("ffmpeg")),
            "ffmpeg",
        )
    {
        healthy = false;
        println!("fail recording: {error}");
    }
    if !healthy {
        bail!("doctor found configuration failures; no services were started");
    }
    Ok(())
}

struct RuntimePaths {
    socket: PathBuf,
    lock: PathBuf,
}

impl RuntimePaths {
    fn new(config: &Config) -> Result<Self> {
        let uid = unsafe { libc::geteuid() };
        let user_runtime = PathBuf::from(format!("/run/user/{uid}"));
        let directory = if user_runtime.exists() {
            validate_private_directory(&user_runtime)?;
            user_runtime.join("opencode-browser-mcp")
        } else {
            PathBuf::from("/tmp").join(format!("opencode-browser-mcp-{uid}"))
        };
        if directory.exists() {
            validate_private_directory(&directory)?;
        }
        let profile_id = xxh3_64(config.profile.as_os_str().as_bytes());
        Ok(Self::from_socket(
            directory.join(format!("broker-{profile_id:016x}.sock")),
        ))
    }

    fn prepare_parent(&self) -> Result<()> {
        let parent = self
            .socket
            .parent()
            .ok_or_else(|| anyhow!("broker socket has no parent directory"))?;
        if !parent.exists() {
            match fs::DirBuilder::new().mode(0o700).create(parent) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to create {}", parent.display()));
                }
            }
        }
        validate_private_directory(parent)
    }

    fn from_socket(socket: PathBuf) -> Self {
        let mut lock = socket.as_os_str().to_owned();
        lock.push(".lock");
        Self {
            socket,
            lock: PathBuf::from(lock),
        }
    }
}

fn validate_private_directory(directory: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(directory)
        .with_context(|| format!("failed to inspect {}", directory.display()))?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        bail!(
            "broker socket parent must be a user-private directory: {}",
            directory.display()
        );
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        bail!(
            "broker socket parent is not owned by the current user: {}",
            directory.display()
        );
    }
    Ok(())
}

fn resolve_secrets_file(config: &mut Config, directory: &Path) -> Result<()> {
    if let Some(path) = config
        .secrets_file
        .as_mut()
        .filter(|path| path.is_relative())
    {
        // Keep the final symlink for Secrets::load to reject.
        *path = std::path::absolute(directory.join(&*path))
            .context("cannot resolve configured secrets file")?;
    }
    Ok(())
}

async fn bridge(paths: RuntimePaths, direct_tools: bool, mut config: Config) -> Result<()> {
    let workspace = std::env::current_dir().context("failed to resolve the adapter workspace")?;
    let legacy_secrets = config
        .secrets_file
        .clone()
        .filter(|path| path.is_relative());
    resolve_secrets_file(&mut config, &workspace)?;
    // The broker receives the workspace explicitly, including on reconnect.
    // An idle stdio transport doesn't need to pin the workspace on disk.
    std::env::set_current_dir("/").context("failed to release the adapter working directory")?;
    let adapter = Arc::new(Adapter {
        paths,
        workspace,
        legacy_secrets,
        direct_tools,
        config,
        broker: Mutex::new(None),
    });
    // Validate configuration before publishing the stdio MCP server, as before.
    adapter.connection().await?;
    let follower = adapter.clone();
    tokio::spawn(async move { follower.follow_broker().await });
    adapter
        .serve(rmcp::transport::stdio())
        .await
        .context("failed to initialize browser MCP adapter")?
        .waiting()
        .await
        .context("browser MCP adapter failed")?;
    Ok(())
}

type BrokerClient = RunningService<RoleClient, ()>;

struct Adapter {
    paths: RuntimePaths,
    workspace: PathBuf,
    legacy_secrets: Option<PathBuf>,
    direct_tools: bool,
    config: Config,
    broker: Mutex<Option<Arc<BrokerClient>>>,
}

impl Adapter {
    /// Rejoins a replacement broker without waiting for the next request.
    /// Otherwise that broker would close the browser under this idle session
    /// once its other adapters leave. Waits for a running broker instead of
    /// starting one, but like any request it replaces an older version.
    async fn follow_broker(&self) {
        loop {
            sleep(REJOIN_INTERVAL).await;
            let lost = self
                .broker
                .lock()
                .await
                .as_ref()
                // Empty after a failed reconnect.
                .is_none_or(|client| client.is_transport_closed());
            // A live broker publishes its socket and holds the lease; a killed
            // one leaves only the socket.
            if lost
                && self.paths.socket.exists()
                && matches!(lease_is_available(&self.paths.lock), Ok(false))
                && let Err(error) = self.connection().await
            {
                warn!(%error, "could not rejoin the browser broker");
                sleep(REJOIN_BACKOFF).await;
            }
        }
    }

    async fn connection(&self) -> Result<Arc<BrokerClient>> {
        let mut current = self.broker.lock().await;
        if let Some(client) = current.as_ref() {
            if !client.is_closed() && !client.is_transport_closed() {
                return Ok(client.clone());
            }
            warn!("browser broker connection lost; reconnecting the adapter");
            client.cancellation_token().cancel();
            *current = None;
        }
        let stream = connect_current_broker(
            &self.paths,
            self.direct_tools,
            &self.config,
            &self.workspace,
            self.legacy_secrets.as_deref(),
        )
        .await?;
        let client = Arc::new(
            timeout(HANDSHAKE_TIMEOUT, ().serve(stream))
                .await
                .context("timed out initializing broker MCP connection")?
                .context("failed to initialize broker MCP connection")?,
        );
        *current = Some(client.clone());
        Ok(client)
    }

    async fn forward(
        &self,
        request: ClientRequest,
        context: RequestContext<rmcp::RoleServer>,
    ) -> Result<ServerResult, rmcp::ErrorData> {
        let client = self.connection().await.map_err(|error| {
            rmcp::ErrorData::internal_error(format!("browser broker unavailable: {error}"), None)
        })?;
        if context.ct.is_cancelled() {
            return Err(rmcp::ErrorData::internal_error(
                "browser request cancelled before dispatch",
                None,
            ));
        }
        let operation_timeout = Duration::from_secs(self.config.operation_seconds);
        let budget = match &request {
            ClientRequest::ListToolsRequest(_) => super::CATALOG_TIMEOUT,
            ClientRequest::CallToolRequest(call) => {
                tool_budget(&call.params.name, operation_timeout)
            }
            _ => operation_timeout,
        };
        let request_timeout = budget + HANDSHAKE_TIMEOUT;
        let handle = client
            .send_cancellable_request(
                request,
                PeerRequestOptions::with_timeout(request_timeout).with_meta(context.meta.clone()),
            )
            .await
            .map_err(adapter_request_error)?;
        let request_id = handle.id.clone();
        // A dispatched operation may already have taken effect. Never replay it
        // after a disconnect; the next request reconnects and reconciles ownership.
        let result = tokio::select! {
            result = handle.await_response() => result,
            _ = context.ct.cancelled() => {
                let _ = client.notify_cancelled(CancelledNotificationParam::new(
                    Some(request_id),
                    Some("upstream request cancelled".into()),
                )).await;
                Err(ServiceError::Cancelled { reason: Some("upstream request cancelled".into()) })
            }
        };
        result.map_err(adapter_request_error)
    }
}

fn adapter_request_error(error: ServiceError) -> rmcp::ErrorData {
    match error {
        ServiceError::McpError(error) => error,
        error => {
            warn!(%error, "browser broker request interrupted; request was not replayed");
            rmcp::ErrorData::internal_error(
                format!(
                    "Browser broker request interrupted: {error}. The action may have taken effect; inspect browser state before retrying. Subsequent calls reconnect automatically."
                ),
                None,
            )
        }
    }
}

impl ServerHandler for Adapter {
    fn get_info(&self) -> ServerConfig {
        browser_server_info()
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<rmcp::RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        match self
            .forward(
                ClientRequest::ListToolsRequest(ListToolsRequest {
                    method: Default::default(),
                    params: request,
                    extensions: Default::default(),
                }),
                context,
            )
            .await?
        {
            ServerResult::ListToolsResult(mut result) => {
                // The internal legacy link omits the completion discriminator.
                result.result_type.get_or_insert(ResultType::COMPLETE);
                Ok(result)
            }
            _ => Err(rmcp::ErrorData::internal_error(
                "unexpected broker tool list",
                None,
            )),
        }
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        match self
            .forward(
                ClientRequest::CallToolRequest(CallToolRequest::new(request)),
                context,
            )
            .await
        {
            Ok(ServerResult::CallToolResult(mut result)) => {
                // The internal broker link can negotiate a legacy protocol. Restore
                // its implicit completion before rmcp encodes for the external peer.
                result.result_type.get_or_insert(ResultType::COMPLETE);
                Ok(result.into())
            }
            Ok(_) => Err(rmcp::ErrorData::internal_error(
                "unexpected broker tool response",
                None,
            )),
            Err(error) => Ok(CallToolResult::error(vec![ContentBlock::text(error.message)]).into()),
        }
    }
}

async fn connect_current_broker(
    paths: &RuntimePaths,
    direct_tools: bool,
    config: &Config,
    workspace: &Path,
    legacy_secrets: Option<&Path>,
) -> Result<UnixStream> {
    if !workspace.is_dir() {
        bail!(
            "browser adapter workspace no longer exists: {}",
            workspace.display()
        );
    }
    let deadline = Instant::now() + BROKER_START_TIMEOUT;
    let mut upgrade = false;
    loop {
        if Instant::now() >= deadline {
            bail!("managed browser broker did not become current within {BROKER_START_TIMEOUT:?}");
        }
        let mut stream = connect_or_start(paths, config, deadline, upgrade).await?;
        let pid = peer_pid(&stream)?;
        match client_handshake(
            &mut stream,
            direct_tools,
            config,
            Some(&PACKAGE_VERSION),
            Some(workspace),
        )
        .await?
        {
            ConnectResponse::Accepted => return Ok(stream),
            ConnectResponse::ConfigMismatch => bail!(CONFIG_MISMATCH),
            ConnectResponse::Restarting => {
                upgrade = true;
                info!(adapter_version = %*PACKAGE_VERSION, "browser broker restarting for upgrade");
            }
            ConnectResponse::Legacy => {
                // A broker from before the workspace handshake may still
                // support graceful version negotiation.
                let Some((response, probe_config)) =
                    probe_legacy_broker(paths, config, workspace, legacy_secrets, pid).await?
                else {
                    continue;
                };
                match response {
                    ConnectResponse::Restarting => {
                        upgrade = true;
                        info!(adapter_version = %*PACKAGE_VERSION, "browser broker restarting for upgrade");
                    }
                    ConnectResponse::Legacy => {
                        let observed = broker_peer(&stream)?;
                        if replace_compatible_legacy(paths, &probe_config, &observed).await? {
                            info!(pid, adapter_version = %*PACKAGE_VERSION, "replacing legacy browser broker");
                        }
                    }
                    ConnectResponse::Accepted => {
                        bail!(
                            "managed browser broker supports version negotiation but rejected the workspace handshake"
                        );
                    }
                    ConnectResponse::ConfigMismatch => bail!(CONFIG_MISMATCH),
                }
            }
        }
        sleep(Duration::from_millis(50)).await;
    }
}

async fn probe_legacy_broker(
    paths: &RuntimePaths,
    config: &Config,
    workspace: &Path,
    legacy_secrets: Option<&Path>,
    pid: libc::pid_t,
) -> Result<Option<(ConnectResponse, Config)>> {
    let mut probe_config = config.clone();
    loop {
        let Some(mut probe) = connect_or_absent(&paths.socket).await? else {
            return Ok(None);
        };
        if peer_pid(&probe)? != pid {
            return Ok(None);
        }
        let response = client_handshake(
            &mut probe,
            false,
            &probe_config,
            Some(&PACKAGE_VERSION),
            None,
        )
        .await?;
        // Older brokers compared their unnormalized secrets path literally.
        // Only try that spelling when it resolves in the old broker's cwd.
        if matches!(
            response,
            ConnectResponse::ConfigMismatch | ConnectResponse::Legacy
        ) && let Some(relative) = legacy_secrets
            && probe_config.secrets_file == config.secrets_file
            && peer_workspace(pid).ok().as_deref() == Some(workspace)
        {
            probe_config.secrets_file = Some(relative.to_path_buf());
            if response == ConnectResponse::Legacy {
                return Ok(Some((response, probe_config)));
            }
            continue;
        }
        return Ok(Some((response, probe_config)));
    }
}

async fn connect_or_start(
    paths: &RuntimePaths,
    config: &Config,
    deadline: Instant,
    upgrade: bool,
) -> Result<UnixStream> {
    let mut child: Option<tokio::process::Child> = None;
    loop {
        if let Some(stream) = connect_or_absent(&paths.socket).await? {
            if let Some(mut child) = child.take() {
                tokio::spawn(async move {
                    if let Err(error) = child.wait().await {
                        warn!(%error, "failed to reap managed browser broker contender");
                    }
                });
            }
            return Ok(stream);
        }
        if lease_is_available(&paths.lock)? && child.is_none() {
            paths.prepare_parent()?;
            child = Some(spawn_managed_broker(config, upgrade)?);
        }
        if let Some(contender) = child.as_mut()
            && let Some(status) = contender
                .try_wait()
                .context("failed to inspect managed browser broker contender")?
        {
            if !status.success() {
                bail!("managed browser broker exited during startup with {status}");
            }
            child = None;
        }
        if Instant::now() >= deadline {
            if let Some(mut child) = child
                && child.try_wait()?.is_none()
            {
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
            bail!("managed browser broker did not start within {BROKER_START_TIMEOUT:?}");
        }
        sleep(Duration::from_millis(50)).await;
    }
}

struct BrokerPeer {
    pid: libc::pid_t,
    pidfd: OwnedFd,
}

fn broker_peer(stream: &UnixStream) -> Result<BrokerPeer> {
    let pid = peer_pid(stream)?;
    let mut fd = -1;
    let mut length = std::mem::size_of_val(&fd) as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERPIDFD,
            (&raw mut fd).cast(),
            &raw mut length,
        )
    };
    if result == -1 {
        return Err(std::io::Error::last_os_error())
            .context("failed to get a stable browser broker process handle");
    }
    if fd < 0 || length as usize != std::mem::size_of_val(&fd) {
        if fd >= 0 {
            unsafe { libc::close(fd) };
        }
        bail!("browser broker returned an invalid process handle");
    }
    Ok(BrokerPeer {
        pid,
        pidfd: unsafe { OwnedFd::from_raw_fd(fd) },
    })
}

async fn replace_compatible_legacy(
    paths: &RuntimePaths,
    config: &Config,
    observed: &BrokerPeer,
) -> Result<bool> {
    let Some(mut stream) = connect_or_absent(&paths.socket).await? else {
        return Ok(false);
    };
    if peer_pid(&stream)? != observed.pid || !signal_peer(observed, 0)? {
        return Ok(false);
    }
    // Connect is understood by every v5 broker and validates its full configuration.
    if client_handshake(&mut stream, false, config, None, None).await? != ConnectResponse::Accepted
    {
        bail!("legacy browser broker returned an invalid connection response");
    }
    signal_peer(observed, libc::SIGTERM)
}

fn signal_peer(peer: &BrokerPeer, signal: libc::c_int) -> Result<bool> {
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            peer.pidfd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if result == -1 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
        return Err(error).context("failed to signal legacy browser broker");
    }
    Ok(true)
}

fn spawn_managed_broker(config: &Config, upgrade: bool) -> Result<tokio::process::Child> {
    let executable = std::env::current_exe().context("failed to locate the browser MCP binary")?;
    let encoded = serde_json::to_string(config).context("failed to encode broker configuration")?;
    let mut command = tokio::process::Command::new(executable);
    command
        .arg("managed-broker")
        .env(MANAGED_CONFIG_ENV, encoded)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(false);
    if upgrade {
        command.arg("--upgrade");
    }
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
        .spawn()
        .context("failed to start the managed browser broker")
}

async fn connect_or_absent(path: &Path) -> Result<Option<UnixStream>> {
    match UnixStream::connect(path).await {
        Ok(stream) => Ok(Some(stream)),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).context("failed to connect to browser broker"),
    }
}

async fn run_managed_broker(config: Arc<Config>, paths: RuntimePaths, upgrade: bool) -> Result<()> {
    let Some(socket_lease) = try_exclusive_lease(&paths.lock)? else {
        // Concurrent adapters can race to start the broker. The winner owns the
        // lease; every adapter independently waits for its socket.
        return Ok(());
    };
    run_broker(config, paths, socket_lease, upgrade).await
}

async fn run_broker(
    config: Arc<Config>,
    paths: RuntimePaths,
    _socket_lease: File,
    upgrade: bool,
) -> Result<()> {
    let _profile_lease = profile_lease(&config.profile)?;
    super::logging::enable(&config.profile)?;
    let persistence = OwnershipPersistence::open(config.profile.join(STATE_FILE))?;
    let signal = shutdown_signal();
    tokio::pin!(signal);
    let proxy = BrowserProxy::new(config.clone(), persistence).await?;
    // Keep the socket unpublished until initialization succeeds so clients
    // cannot connect to a broker that has not become ready yet.
    let listener = tokio::select! {
        biased;
        _ = &mut signal => {
            return shutdown_proxy(&proxy, false).await;
        }
        listener = bind_socket(&paths) => listener,
    };
    let (listener, socket_guard) = match listener {
        Ok(listener) => listener,
        Err(error) => {
            if let Err(shutdown_error) = shutdown_proxy(&proxy, false).await {
                warn!(%shutdown_error, "browser proxy shutdown after socket bind failure was incomplete");
            }
            return Err(error);
        }
    };
    info!(socket = %paths.socket.display(), profile = %config.profile.display(), "browser broker ready");
    let cleanup_proxy = proxy.clone();
    let cleanup = tokio::spawn(async move {
        let mut timer = interval(cleanup_proxy.cleanup_cadence());
        loop {
            timer.tick().await;
            if let Err(error) = cleanup_proxy.cleanup_idle_sessions().await {
                warn!(%error, "idle browser-page cleanup failed");
            }
        }
    });
    let mut connections = JoinSet::new();
    let (shutdown, _) = watch::channel(false);
    let started = Instant::now();
    let keep_until = if upgrade {
        started + UPGRADE_GRACE
    } else {
        started
    };
    let idle = sleep_until(keep_until.max(started + BROKER_START_TIMEOUT));
    tokio::pin!(idle);
    let exit = loop {
        tokio::select! {
            biased;
            _ = &mut signal => break Ok(false),
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let proxy = proxy.clone();
                    let shutdown = shutdown.subscribe();
                    let config = config.clone();
                    connections.spawn(async move {
                        serve_connection(proxy, stream, shutdown, config).await
                    });
                },
                Err(error) => break Err(error).context("Unix socket accept failed"),
            },
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                match result {
                    Err(error) => warn!(%error, "connection task panicked"),
                    Ok(Err(error)) => warn!(%error, "browser broker connection failed"),
                    Ok(Ok(false)) => {}
                    Ok(Ok(true)) => {
                        info!(version = %*PACKAGE_VERSION, "browser broker stopping for upgrade");
                        break Ok(true);
                    }
                }
                if connections.is_empty() {
                    idle.as_mut().reset(keep_until.max(Instant::now() + MANAGED_IDLE_GRACE));
                }
            }
            _ = &mut idle, if connections.is_empty() => break Ok(false),
        }
    };
    drop(listener);
    drop(socket_guard);
    let _ = shutdown.send(true);
    let _ = timeout(DRAIN_TIMEOUT, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    connections.shutdown().await;
    cleanup.abort();
    let _ = cleanup.await;
    match exit {
        Ok(preserve_browser) => shutdown_proxy(&proxy, preserve_browser).await,
        Err(error) => {
            if let Err(shutdown_error) = shutdown_proxy(&proxy, false).await {
                warn!(%shutdown_error, "browser proxy shutdown after broker failure was incomplete");
            }
            Err(error)
        }
    }
}

fn profile_lease(profile: &Path) -> Result<File> {
    let existed = profile.exists();
    fs::create_dir_all(profile)
        .with_context(|| format!("failed to create profile directory {}", profile.display()))?;
    if !existed {
        fs::set_permissions(profile, fs::Permissions::from_mode(0o700)).with_context(|| {
            format!("failed to restrict profile directory {}", profile.display())
        })?;
    }
    validate_private_directory(profile)?;
    let path = profile.join("opencode-browser-mcp.lock");
    exclusive_lease(&path, "browser profile")
}

fn exclusive_lease(path: &Path, purpose: &str) -> Result<File> {
    try_exclusive_lease(path)?
        .ok_or_else(|| anyhow!("another browser broker owns {purpose} {}", path.display()))
}

fn try_exclusive_lease(path: &Path) -> Result<Option<File>> {
    let lock = open_private_file(path, PrivateFileOpen::Lock)?
        .expect("lock creation must return an open file");
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("failed to lock {}", path.display()))
        }
    }
}

fn validate_owned_regular_file(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    if !metadata.file_type().is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
        || metadata.permissions().mode() & 0o077 != 0
    {
        bail!("refusing unsafe private file {}", path.display());
    }
    Ok(())
}

fn lease_is_available(path: &Path) -> Result<bool> {
    let Some(lock) = open_private_file(path, PrivateFileOpen::Existing)? else {
        return Ok(true);
    };
    match lock.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("failed to inspect lease {}", path.display()))
        }
    }
}

enum PrivateFileOpen {
    Lock,
    Existing,
}

fn open_private_file(path: &Path, kind: PrivateFileOpen) -> Result<Option<File>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => validate_owned_regular_file(path, &metadata)?,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && matches!(kind, PrivateFileOpen::Existing) =>
        {
            return Ok(None);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("failed to inspect {}", path.display()));
        }
    }
    let mut options = OpenOptions::new();
    match kind {
        PrivateFileOpen::Lock => {
            options.create(true).truncate(false).read(true).write(true);
        }
        PrivateFileOpen::Existing => {
            options.read(true);
        }
    }
    let file = options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("failed to open private file {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to inspect opened private file {}", path.display()))?;
    validate_owned_regular_file(path, &metadata)?;
    Ok(Some(file))
}

async fn shutdown_proxy(proxy: &BrowserProxy, preserve_browser: bool) -> Result<()> {
    proxy
        .shutdown(preserve_browser)
        .await
        .context("browser proxy shutdown was incomplete; recovery state was retained")
}

struct SocketGuard {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let Ok(metadata) = fs::symlink_metadata(&self.path) else {
            return;
        };
        if metadata.file_type().is_socket()
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
            && let Err(error) = fs::remove_file(&self.path)
        {
            warn!(%error, socket = %self.path.display(), "failed to remove broker socket");
        }
    }
}

async fn bind_socket(paths: &RuntimePaths) -> Result<(UnixListener, SocketGuard)> {
    match UnixListener::bind(&paths.socket) {
        Ok(listener) => set_socket_mode(&paths.socket, listener),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            match connect_or_absent(&paths.socket).await? {
                Some(_) => bail!("a browser broker already owns {}", paths.socket.display()),
                None => {
                    let metadata = fs::symlink_metadata(&paths.socket)
                        .context("failed to inspect existing broker socket")?;
                    if !metadata.file_type().is_socket()
                        || metadata.uid() != unsafe { libc::geteuid() }
                    {
                        bail!(
                            "refusing to remove unsafe stale broker socket {}",
                            paths.socket.display()
                        );
                    }
                    fs::remove_file(&paths.socket)
                        .context("failed to remove stale broker socket")?;
                    set_socket_mode(
                        &paths.socket,
                        UnixListener::bind(&paths.socket)
                            .context("failed to rebind broker socket")?,
                    )
                }
            }
        }
        Err(error) => Err(error).context("failed to bind broker socket"),
    }
}

fn set_socket_mode(path: &Path, listener: UnixListener) -> Result<(UnixListener, SocketGuard)> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to restrict {}", path.display()))?;
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect bound socket {}", path.display()))?;
    Ok((
        listener,
        SocketGuard {
            path: path.to_path_buf(),
            device: metadata.dev(),
            inode: metadata.ino(),
        },
    ))
}

fn peer_pid(stream: &UnixStream) -> Result<libc::pid_t> {
    let credentials = stream
        .peer_cred()
        .context("failed to read peer credentials")?;
    if credentials.uid() != unsafe { libc::geteuid() } {
        bail!("peer UID does not match broker UID");
    }
    credentials
        .pid()
        .ok_or_else(|| anyhow!("peer did not provide a PID"))
}

fn validate_broker_peer(stream: &UnixStream) -> Result<()> {
    let credentials = stream
        .peer_cred()
        .context("failed to read browser broker credentials")?;
    if credentials.uid() != unsafe { libc::geteuid() } {
        bail!("refusing to connect to a browser broker owned by another user");
    }
    Ok(())
}

fn peer_workspace(pid: libc::pid_t) -> Result<PathBuf> {
    let workspace = fs::read_link(format!("/proc/{pid}/cwd"))
        .with_context(|| format!("failed to resolve workspace for peer {pid}"))?;
    if !workspace.is_dir() {
        bail!("peer workspace is not a directory: {}", workspace.display());
    }
    Ok(workspace)
}

#[derive(Clone)]
struct Connection {
    proxy: BrowserProxy,
    workspace: PathBuf,
    compact: bool,
    lifecycle: Arc<ConnectionLifecycle>,
}

#[derive(Default)]
struct ConnectionLifecycle {
    closed: AtomicBool,
    active: AtomicUsize,
    idle: Notify,
}

impl ConnectionLifecycle {
    fn enter(self: &Arc<Self>) -> Option<ConnectionLease> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        self.active.fetch_add(1, Ordering::SeqCst);
        if self.closed.load(Ordering::SeqCst) {
            self.leave();
            return None;
        }
        Some(ConnectionLease(self.clone()))
    }

    async fn close_and_wait(&self) {
        self.closed.store(true, Ordering::SeqCst);
        while self.active.load(Ordering::SeqCst) != 0 {
            self.idle.notified().await;
        }
    }

    fn leave(&self) {
        if self.active.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.idle.notify_one();
        }
    }
}

struct ConnectionLease(Arc<ConnectionLifecycle>);

impl Drop for ConnectionLease {
    fn drop(&mut self) {
        self.0.leave();
    }
}

fn route_request(
    mut request: CallToolRequestParams,
    meta: &RequestMetaObject,
) -> Result<(String, CallToolRequestParams)> {
    let arguments = request.arguments.get_or_insert_default();
    let opencode = arguments.remove(SESSION_KEY);
    let codex = arguments.remove(CODEX_SESSION_KEY);
    let (client, id) = match (
        meta.get(SESSION_META_KEY),
        opencode.as_ref(),
        codex.as_ref(),
    ) {
        (Some(id), injected, None) => {
            if injected.is_some_and(|injected| injected != id) {
                bail!("browser call contains conflicting agent session identifiers");
            }
            (SessionClient::OpenCode, id)
        }
        (None, Some(id), None) => (SessionClient::OpenCode, id),
        (None, None, Some(id)) => (SessionClient::Codex, id),
        (None, None, None) => bail!(
            "browser call is missing host session identity; use OpenCode MCP session metadata (_meta) or the Codex routing hooks"
        ),
        _ => bail!("browser call contains conflicting agent session identifiers"),
    };
    let id = id
        .as_str()
        .context("browser session identifier must be a string")?;
    Ok((client.owner_id(id)?, request))
}

// TODO: make one tool per action the default and remove help/dispatch once both
// of these hold:
// - Codex reliably finds deferred MCP tools. Check that these are fixed in the
//   Codex release in use (both were open on 2026-12-31):
//   https://github.com/openai/codex/issues/32101 (Code Mode omits tool_search)
//   https://github.com/openai/codex/issues/56973 (full tool names find nothing)
// - Direct tools no longer cost more in Claude Code. Rerun the comparison in
//   docs/evals/2026-12-31-tool-modes.md.
pub(super) fn compact_tools() -> Vec<Tool> {
    let dispatch_schema = json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "minLength": 1,
                "description": "Browser action name."
            },
            "arguments": {
                "type": "object",
                "description": "Arguments for the selected action. Omit when none are needed."
            }
        },
        "required": ["action"],
        "additionalProperties": false
    })
    .as_object()
    .expect("dispatch schema is an object")
    .clone();
    let help_schema = json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "minLength": 1,
                "description": "Action to document. Omit to list action names."
            }
        },
        "additionalProperties": false
    })
    .as_object()
    .expect("help schema is an object")
    .clone();
    vec![
        Tool::new(
            "dispatch",
            "Execute a browser action. Put every action-specific field inside arguments; for example: {\"action\":\"navigate_page\",\"arguments\":{\"url\":\"https://example.com\"}}. Use browser_help first when arguments are unknown.",
            dispatch_schema,
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(false)
                .destructive(true)
                .idempotent(false)
                .open_world(true),
        ),
        Tool::new(
            "help",
            "List browser actions or load the current schema for one action.",
            help_schema,
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(true)
                .destructive(false)
                .idempotent(true)
                .open_world(false),
        ),
    ]
}

fn validate_fields(arguments: &serde_json::Map<String, Value>, allowed: &[&str]) -> Result<()> {
    if let Some(field) = arguments
        .keys()
        .find(|field| !allowed.contains(&field.as_str()))
    {
        bail!("unexpected field {field:?}");
    }
    Ok(())
}

fn expand_dispatch(
    mut request: CallToolRequestParams,
    tools: &[Tool],
) -> Result<CallToolRequestParams> {
    let mut envelope = request.arguments.take().unwrap_or_default();
    validate_fields(&envelope, &["action", "arguments"]).map_err(|error| {
        anyhow!("{error}; action-specific fields must be nested under \"arguments\"")
    })?;
    let action = envelope
        .remove("action")
        .and_then(|value| value.as_str().map(str::to_owned))
        .filter(|action| !action.is_empty())
        .ok_or_else(|| anyhow!("browser_dispatch requires a non-empty string action"))?;
    if browser_tool(tools, &action).is_none() {
        bail!("unknown browser action {action:?}; call browser_help to list available actions");
    }
    let arguments = match envelope.remove("arguments") {
        Some(Value::Object(arguments)) => arguments,
        Some(_) => bail!("browser_dispatch arguments must be an object"),
        None => Default::default(),
    };
    if arguments.contains_key(SESSION_KEY) || arguments.contains_key(CODEX_SESSION_KEY) {
        bail!("browser action arguments contain a reserved routing field");
    }
    request.name = action.into();
    request.arguments = Some(arguments);
    Ok(request)
}

fn compact_help(request: CallToolRequestParams, tools: &[Tool]) -> Result<CallToolResult> {
    let mut arguments = request.arguments.unwrap_or_default();
    validate_fields(&arguments, &["action"])?;
    let action = match arguments.remove("action") {
        Some(Value::String(action)) if !action.is_empty() => Some(action),
        Some(_) => bail!("browser_help action must be a non-empty string"),
        None => None,
    };
    if let Some(action) = action {
        let tool = browser_tool(tools, &action)
            .ok_or_else(|| anyhow!("unknown browser action {action:?}; call browser_help without an action to list available actions"))?;
        let text = super::actions::help(tool);
        return Ok(CallToolResult::success(vec![ContentBlock::text(text)]));
    }
    let mut actions = tools
        .iter()
        .map(|tool| tool.name.to_string())
        .collect::<Vec<_>>();
    actions.sort_unstable();
    let text = format!(
        "Available browser actions: {}\nUse browser_help with an action to load its schema.",
        actions.join(", ")
    );
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

impl ServerHandler for Connection {
    fn get_info(&self) -> ServerConfig {
        browser_server_info()
    }
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<rmcp::RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        let tools = if self.compact {
            compact_tools()
        } else {
            bounded_request(
                super::CATALOG_TIMEOUT,
                &context,
                self.proxy.catalog.get(&self.workspace),
            )
            .await
            .map_err(|error| rmcp::ErrorData::internal_error(error.to_string(), None))?
            .tools
            .iter()
            .filter(|tool| tool.name != "batch")
            .cloned()
            .collect()
        };
        // Protocol 2026-07-28 requires both cache fields on list results; the
        // catalog follows this connection's workspace and DevTools version.
        Ok(ListToolsResult::with_all_items(tools)
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private))
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        if self.compact && request.name != "dispatch" && request.name != "help" {
            return Err(rmcp::ErrorData::invalid_params(
                "tool not found; use browser_dispatch or browser_help",
                None,
            ));
        }
        let _lease = match self.lifecycle.enter() {
            Some(lease) => lease,
            None => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    "browser connection is closed",
                )])
                .into());
            }
        };
        let typed_action = (!self.compact).then(|| request.name.clone());
        let budget = tool_budget(&request.name, self.proxy.operation_timeout);
        let span = tracing::info_span!("browser_request", request_id = ?context.id, tool = %request.name, session_id = tracing::field::Empty);
        let result: Result<_> = bounded_request(budget, &context, async {
            info!(
                timeout_seconds = budget.as_secs(),
                workspace = %self.workspace.display(),
                "browser request started"
            );
            let (id, mut request) = route_request(request, &context.meta)?;
            tracing::Span::current().record("session_id", &id);
            let observing = request.name == "status"
                || (self.compact
                    && request.name == "dispatch"
                    && request
                        .arguments
                        .as_ref()
                        .and_then(|args| args.get("action"))
                        .and_then(Value::as_str)
                        == Some("status"));
            if observing {
                let tools = super::actions::builtins(false);
                if self.compact {
                    request = expand_dispatch(request, &tools)?;
                }
                super::actions::validate(
                    browser_tool(&tools, "status").expect("builtin status"),
                    request
                        .arguments
                        .as_ref()
                        .unwrap_or(&serde_json::Map::new()),
                )?;
                return self.proxy.status(&self.workspace, &id).await;
            }
            if self.compact && request.name == "help" {
                let builtins = super::actions::builtins(self.proxy.config.secrets_file.is_some());
                if request
                    .arguments
                    .as_ref()
                    .and_then(|args| args.get("action"))
                    .and_then(Value::as_str)
                    .is_some_and(|action| browser_tool(&builtins, action).is_some())
                {
                    return compact_help(request, &builtins);
                }
            }
            info!("waiting for Chrome DevTools tool catalog");
            let catalog = self.proxy.catalog.get(&self.workspace).await?;
            info!("Chrome DevTools tool catalog available");
            if self.compact {
                match request.name.as_ref() {
                    "dispatch" => request = expand_dispatch(request, &catalog.tools)?,
                    "help" => return compact_help(request, &catalog.tools),
                    _ => unreachable!("compact tool name checked above"),
                }
            }
            if !self.compact && request.name == "batch" {
                bail!("batch is unavailable in direct-tools mode; call individual tools");
            }
            let tool =
                browser_tool(&catalog.tools, &request.name).context("unknown browser action")?;
            super::actions::validate(
                tool,
                request
                    .arguments
                    .as_ref()
                    .unwrap_or(&serde_json::Map::new()),
            )?;
            if request.name == "batch" {
                super::actions::batch_steps(
                    request
                        .arguments
                        .as_ref()
                        .context("batch arguments missing")?,
                    &catalog.tools,
                )?;
            }
            self.proxy
                .route_call(&catalog, &self.workspace, &id, request, &context)
                .await
        })
        .instrument(span)
        .await;
        Ok(super::responses::model_result(
            result.unwrap_or_else(|error| {
                CallToolResult::error(vec![ContentBlock::text(format!("{error:#}"))])
            }),
            typed_action.as_deref(),
        )
        .into())
    }
}

fn tool_budget(name: &str, operation_timeout: Duration) -> Duration {
    if name == "help" {
        super::CATALOG_TIMEOUT
    } else {
        operation_timeout
    }
}

async fn bounded_request<T>(
    budget: Duration,
    context: &RequestContext<rmcp::RoleServer>,
    request: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    fn interrupted(reason: impl std::fmt::Display) -> anyhow::Error {
        anyhow!(
            "Browser request {reason}. The action may have taken effect; inspect browser state before retrying. Interrupted workers are replaced on the next call."
        )
    }

    let started = Instant::now();
    let result = tokio::select! {
        biased;
        _ = context.ct.cancelled() => Err(interrupted("cancelled")),
        result = timeout(budget, std::panic::AssertUnwindSafe(request).catch_unwind()) => match result {
            Ok(Ok(result)) => result,
            Ok(Err(payload)) => Err(interrupted(format_args!("panicked: {}", super::panic_message(payload.as_ref())))),
            Err(_) => Err(interrupted(format_args!("exceeded its {}-second deadline", budget.as_secs()))),
        },
    };
    match &result {
        Ok(_) => info!(
            elapsed_ms = started.elapsed().as_millis(),
            "browser request finished"
        ),
        Err(error) => {
            warn!(error = %format_args!("{error:#}"), elapsed_ms = started.elapsed().as_millis(), "browser request failed")
        }
    }
    result
}

fn browser_server_info() -> ServerConfig {
    ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        .with_server_info(Implementation::from_build_env())
        .with_instructions(
            "Drives the user's shared Chromium browser; each conversation owns its pages (p1, p2, ...).\n\
             Common calls: new_page({url}), navigate_page({url}), take_snapshot({find, interactive, maxLines}), \
             click({uid}), fill({uid, value}), fill_form({elements: [{uid, value}]}), press_key({key}), \
             wait_for({text: [\"...\"]}), evaluate_script({function: \"() => ...\"}), list_pages(), close_page({page}).\n\
             Loop: reuse the current page, navigate, snapshot for element UIDs, act, then verify on the page.\n\
             Keep output small: scope snapshots, and extract data with evaluate_script returning only the \
             fields you need (from code, its result is {value}). UIDs expire on navigation; re-snapshot when one is missing.\n\
             For logins or CAPTCHAs, handoff({mode: \"start\"}), end your turn, and resume after the user \
             confirms. Close pages you opened."
                .to_owned(),
        )
}

async fn serve_connection(
    proxy: BrowserProxy,
    stream: UnixStream,
    mut shutdown: watch::Receiver<bool>,
    config: Arc<Config>,
) -> Result<bool> {
    let mut stream = stream;
    let pid = peer_pid(&stream)?;
    let Some(request) = server_handshake(&mut stream, &config, &PACKAGE_VERSION).await? else {
        return Ok(true);
    };
    let (compact, workspace) = match request {
        HandshakeRequest::Connect {
            direct_tools,
            workspace,
            ..
        } => (
            !direct_tools,
            match workspace {
                Some(path) => path,
                None => peer_workspace(pid)?,
            },
        ),
        HandshakeRequest::Release {
            session_id, client, ..
        } => {
            let owner = client.owner_id(&session_id)?;
            let queued = client == SessionClient::Codex;
            if queued {
                // This connection task keeps the broker alive until cleanup completes.
                stream.write_u8(ACCEPTED_RESPONSE).await?;
                stream.flush().await?;
            }
            let result = proxy.release_session(&owner).await;
            if !queued {
                stream.write_u8(u8::from(result.is_ok())).await?;
                stream.flush().await?;
            }
            result?;
            return Ok(false);
        }
    };
    let lifecycle = Arc::new(ConnectionLifecycle::default());
    let service = Connection {
        proxy: proxy.clone(),
        workspace,
        compact,
        lifecycle: lifecycle.clone(),
    }
    .serve(stream)
    .await
    .context("failed to initialize MCP connection")?;
    let cancellation = service.cancellation_token();
    let waiting = service.waiting();
    tokio::pin!(waiting);
    let result = tokio::select! {
        result = &mut waiting => result,
        changed = shutdown.changed() => {
            if changed.is_ok() && *shutdown.borrow() {
                lifecycle.close_and_wait().await;
                cancellation.cancel();
            }
            waiting.await
        }
    }
    .context("MCP connection failed");
    lifecycle.close_and_wait().await;
    result?;
    Ok(false)
}

#[derive(Debug, Eq, PartialEq)]
enum ConnectResponse {
    Accepted,
    Restarting,
    Legacy,
    ConfigMismatch,
}

async fn client_handshake(
    stream: &mut UnixStream,
    direct_tools: bool,
    config: &Config,
    version: Option<&Version>,
    workspace: Option<&Path>,
) -> Result<ConnectResponse> {
    timeout(HANDSHAKE_TIMEOUT, async {
        let written = write_handshake(
            stream,
            &HandshakeRequest::Connect {
                direct_tools,
                version: version.cloned(),
                config: config.clone(),
                workspace: workspace.map(Path::to_owned),
            },
        )
        .await;
        if let Err(error) = written {
            if version.is_some() && is_transient_disconnect(&error) {
                return Ok(ConnectResponse::Legacy);
            }
            return Err(error);
        }
        match stream.read_u8().await {
            Ok(ACCEPTED_RESPONSE) => Ok(ConnectResponse::Accepted),
            Ok(CONFIG_MISMATCH_RESPONSE) => Ok(ConnectResponse::ConfigMismatch),
            Ok(RESTARTING_RESPONSE) if version.is_some() => Ok(ConnectResponse::Restarting),
            Ok(WORKSPACE_REJECTED_RESPONSE) => {
                bail!("browser adapter workspace is no longer an absolute directory")
            }
            Ok(_) => bail!("browser broker rejected MCP adapter"),
            Err(error)
                if version.is_some()
                    && matches!(
                        error.kind(),
                        std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::BrokenPipe
                    ) =>
            {
                Ok(ConnectResponse::Legacy)
            }
            Err(error) => Err(error.into()),
        }
    })
    .await
    .context("timed out negotiating with browser broker")?
}

async fn server_handshake(
    stream: &mut UnixStream,
    config: &Config,
    broker_version: &Version,
) -> Result<Option<HandshakeRequest>> {
    timeout(HANDSHAKE_TIMEOUT, async {
        let mut request = read_handshake(stream).await?;
        let request_config = match &mut request {
            HandshakeRequest::Connect { config, .. } | HandshakeRequest::Release { config, .. } => {
                config
            }
        };
        if request_config != config
            && request_config
                .secrets_file
                .as_deref()
                .is_some_and(Path::is_relative)
        {
            resolve_secrets_file(request_config, &peer_workspace(peer_pid(stream)?)?)?;
        }
        if request_config != config {
            stream.write_u8(CONFIG_MISMATCH_RESPONSE).await?;
            stream.flush().await?;
            bail!(CONFIG_MISMATCH);
        }
        if let HandshakeRequest::Connect {
            workspace: Some(path),
            ..
        } = &request
            && (!path.is_absolute() || !path.is_dir())
        {
            stream.write_u8(WORKSPACE_REJECTED_RESPONSE).await?;
            stream.flush().await?;
            bail!(
                "browser adapter workspace is not an absolute directory: {}",
                path.display()
            );
        }
        if let HandshakeRequest::Connect {
            version: Some(version),
            ..
        } = &request
            && supersedes(version, broker_version)
        {
            stream.write_u8(RESTARTING_RESPONSE).await?;
            stream.flush().await?;
            return Ok(None);
        }
        if matches!(request, HandshakeRequest::Connect { .. }) {
            stream.write_u8(ACCEPTED_RESPONSE).await?;
            stream.flush().await?;
        }
        Ok(Some(request))
    })
    .await
    .context("timed out negotiating browser broker connection")?
}

enum HandshakeRequest {
    Connect {
        direct_tools: bool,
        version: Option<Version>,
        config: Config,
        workspace: Option<PathBuf>,
    },
    Release {
        session_id: String,
        client: SessionClient,
        config: Config,
    },
}

async fn write_handshake(stream: &mut UnixStream, request: &HandshakeRequest) -> Result<()> {
    stream.write_all(HANDSHAKE_MAGIC).await?;
    match request {
        HandshakeRequest::Connect {
            direct_tools,
            version,
            config,
            workspace,
        } => {
            stream
                .write_u8(if workspace.is_some() {
                    WORKSPACE_CONNECT_HANDSHAKE
                } else if version.is_some() {
                    VERSIONED_CONNECT_HANDSHAKE
                } else {
                    CONNECT_HANDSHAKE
                })
                .await?;
            if let Some(version) = version {
                write_bounded_string(stream, &version.to_string(), MAX_VERSION_BYTES).await?;
            }
            stream.write_u8(u8::from(*direct_tools)).await?;
            write_config(stream, config).await?;
            if let Some(path) = workspace {
                let bytes = path.as_os_str().as_bytes();
                if version.is_none() || !path.is_absolute() || bytes.len() > MAX_WORKSPACE_BYTES {
                    bail!("invalid browser adapter workspace");
                }
                stream.write_u16(bytes.len() as u16).await?;
                stream.write_all(bytes).await?;
            }
        }
        HandshakeRequest::Release {
            session_id,
            client,
            config,
        } => {
            client.validate_id(session_id)?;
            let bytes = session_id.as_bytes();
            stream
                .write_u8(match client {
                    SessionClient::OpenCode => RELEASE_HANDSHAKE,
                    SessionClient::Codex => CODEX_RELEASE_HANDSHAKE,
                })
                .await?;
            if *client == SessionClient::Codex {
                stream.write_all(&[1, 1]).await?;
            }
            stream.write_u32(bytes.len() as u32).await?;
            stream.write_all(bytes).await?;
            write_config(stream, config).await?;
        }
    }
    stream.flush().await?;
    Ok(())
}

async fn read_handshake(stream: &mut UnixStream) -> Result<HandshakeRequest> {
    let mut magic = [0; HANDSHAKE_MAGIC.len()];
    stream.read_exact(&mut magic).await?;
    if magic != HANDSHAKE_MAGIC {
        bail!("invalid browser broker handshake");
    }
    match stream.read_u8().await? {
        kind @ (CONNECT_HANDSHAKE | VERSIONED_CONNECT_HANDSHAKE | WORKSPACE_CONNECT_HANDSHAKE) => {
            let version = if kind != CONNECT_HANDSHAKE {
                let version =
                    read_bounded_string(stream, MAX_VERSION_BYTES, "adapter version").await?;
                Some(Version::parse(&version).context("invalid adapter version")?)
            } else {
                None
            };
            let direct_tools = match stream.read_u8().await? {
                0 => false,
                1 => true,
                _ => bail!("invalid browser tool mode"),
            };
            let config = read_config(stream).await?;
            let workspace = if kind == WORKSPACE_CONNECT_HANDSHAKE {
                let length = usize::from(stream.read_u16().await?);
                if length == 0 || length > MAX_WORKSPACE_BYTES {
                    bail!("invalid browser adapter workspace length");
                }
                let mut bytes = vec![0; length];
                stream.read_exact(&mut bytes).await?;
                Some(PathBuf::from(std::ffi::OsStr::from_bytes(&bytes)))
            } else {
                None
            };
            Ok(HandshakeRequest::Connect {
                direct_tools,
                version,
                config,
                workspace,
            })
        }
        kind @ (RELEASE_HANDSHAKE | CODEX_RELEASE_HANDSHAKE) => {
            let client = if kind == RELEASE_HANDSHAKE {
                SessionClient::OpenCode
            } else {
                if stream.read_u8().await? != 1 || stream.read_u8().await? != 1 {
                    bail!("invalid queued Codex session release");
                }
                SessionClient::Codex
            };
            let length = stream.read_u32().await? as usize;
            if length == 0 || length > MAX_SESSION_ID_BYTES {
                bail!("invalid browser session identifier length");
            }
            let mut session_id = vec![0; length];
            stream.read_exact(&mut session_id).await?;
            let session_id =
                String::from_utf8(session_id).context("browser session identifier is not UTF-8")?;
            client.validate_id(&session_id)?;
            Ok(HandshakeRequest::Release {
                session_id,
                client,
                config: read_config(stream).await?,
            })
        }
        _ => bail!("invalid browser broker request"),
    }
}

async fn write_bounded_string(stream: &mut UnixStream, value: &str, maximum: usize) -> Result<()> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > maximum {
        bail!("broker handshake string has an invalid length");
    }
    stream.write_u16(bytes.len() as u16).await?;
    stream.write_all(bytes).await?;
    Ok(())
}

async fn read_bounded_string(
    stream: &mut UnixStream,
    maximum: usize,
    description: &str,
) -> Result<String> {
    let length = stream.read_u16().await? as usize;
    if length == 0 || length > maximum {
        bail!("invalid {description} length");
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    String::from_utf8(bytes).with_context(|| format!("{description} is not UTF-8"))
}

async fn write_config(stream: &mut UnixStream, config: &Config) -> Result<()> {
    let bytes = serde_json::to_vec(config).context("failed to encode browser configuration")?;
    if bytes.len() > MAX_CONFIG_BYTES {
        bail!("browser configuration is too large");
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

async fn read_config(stream: &mut UnixStream) -> Result<Config> {
    let length = stream.read_u32().await? as usize;
    if length == 0 || length > MAX_CONFIG_BYTES {
        bail!("invalid browser configuration length");
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).context("invalid browser configuration")
}

async fn expect_acceptance(stream: &mut UnixStream, action: &str) -> Result<()> {
    match stream.read_u8().await? {
        ACCEPTED_RESPONSE => Ok(()),
        CONFIG_MISMATCH_RESPONSE => {
            bail!(CONFIG_MISMATCH)
        }
        _ => bail!("browser broker rejected {action}"),
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .expect("install SIGINT handler");
        let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .expect("install SIGHUP handler");
        tokio::select! {
            _ = term.recv() => {},
            _ = interrupt.recv() => {},
            _ = hangup.recv() => {},
        }
    }
}

async fn release_session(paths: &RuntimePaths, config: &Config, session_id: &str) -> Result<()> {
    SessionClient::OpenCode.validate_id(session_id)?;
    timeout(RELEASE_CONTROL_TIMEOUT, async {
        loop {
            let result = async {
                let mut stream =
                    connect_or_start(paths, config, Instant::now() + BROKER_START_TIMEOUT, false)
                        .await?;
                validate_broker_peer(&stream)?;
                write_handshake(
                    &mut stream,
                    &HandshakeRequest::Release {
                        session_id: session_id.to_owned(),
                        client: SessionClient::OpenCode,
                        config: config.clone(),
                    },
                )
                .await?;
                expect_acceptance(&mut stream, "session release").await
            }
            .await;
            match result {
                Ok(()) => return Ok(()),
                Err(error) if is_transient_disconnect(&error) => {
                    sleep(Duration::from_millis(50)).await;
                }
                Err(error) => return Err(error),
            }
        }
    })
    .await
    .context("timed out waiting for browser session release")?
}

pub(super) async fn queue_codex_release(
    mut config: Config,
    profile: Option<PathBuf>,
    session_id: String,
) -> Result<()> {
    timeout(Duration::from_secs(2), async {
        // Codex's three-second hook deadline includes configuration and IPC.
        config.resolve(profile).await?;
        let paths = RuntimePaths::new(&config)?;
        // A stopped broker has no live owned tabs. Cleanup must not start a browser.
        let Some(mut stream) = connect_or_absent(&paths.socket).await? else {
            return Ok(());
        };
        validate_broker_peer(&stream)?;
        write_handshake(
            &mut stream,
            &HandshakeRequest::Release {
                session_id,
                client: SessionClient::Codex,
                config,
            },
        )
        .await?;
        expect_acceptance(&mut stream, "Codex session release").await
    })
    .await
    .context("timed out queueing Codex browser session release")?
}

fn is_transient_disconnect(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::NotConnected
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use futures_util::FutureExt;
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn newer_builds_of_the_same_version_replace_the_broker() {
        let v = |text: &str| Version::parse(text).unwrap();
        assert!(supersedes(&v("2.1.11"), &v("2.1.10+900")));
        assert!(supersedes(&v("2.1.10+901"), &v("2.1.10+900")));
        assert!(supersedes(&v("2.1.10+1"), &v("2.1.10")));
        assert!(!supersedes(&v("2.1.10+900"), &v("2.1.10+900")));
        assert!(!supersedes(&v("2.1.10+899"), &v("2.1.10+900")));
        assert!(!supersedes(&v("2.1.10"), &v("2.1.10+1")));
        assert!(!supersedes(&v("2.1.9+999"), &v("2.1.10+1")));
        assert!(!PACKAGE_VERSION.build.is_empty());
    }

    fn session_meta(id: impl Into<Value>) -> RequestMetaObject {
        let mut meta = RequestMetaObject::default();
        meta.insert(SESSION_META_KEY.to_owned(), id.into());
        meta
    }

    #[tokio::test]
    async fn adapter_restores_list_and_call_completion_for_modern_clients_only() {
        struct Broker;
        impl ServerHandler for Broker {
            async fn list_tools(
                &self,
                _request: Option<PaginatedRequestParams>,
                _context: RequestContext<rmcp::RoleServer>,
            ) -> Result<ListToolsResult, rmcp::ErrorData> {
                Ok(ListToolsResult::default()
                    .with_ttl_ms(0)
                    .with_cache_scope(rmcp::model::CacheScope::Private))
            }

            async fn call_tool(
                &self,
                _request: CallToolRequestParams,
                _context: RequestContext<rmcp::RoleServer>,
            ) -> Result<CallToolResponse, rmcp::ErrorData> {
                Ok(CallToolResult::error(vec![ContentBlock::text("test error")]).into())
            }
        }
        let (server_io, client_io) = tokio::io::duplex(4096);
        let (broker, internal) = tokio::join!(Broker.serve(server_io), ().serve(client_io));
        let broker = broker.unwrap();
        let internal = Arc::new(internal.unwrap());
        let call = || CallToolRequestParams::new("dispatch");
        assert_eq!(internal.call_tool(call()).await.unwrap().result_type, None);
        let adapter = || Adapter {
            paths: RuntimePaths {
                socket: PathBuf::new(),
                lock: PathBuf::new(),
            },
            workspace: PathBuf::from("/"),
            legacy_secrets: None,
            direct_tools: false,
            config: Cli::try_parse_from(["browser-mcp", "--headless=true"])
                .unwrap()
                .config,
            broker: Mutex::new(Some(internal.clone())),
        };
        let (modern_io, adapter_io) = tokio::io::duplex(4096);
        let (legacy_io, legacy_adapter_io) = tokio::io::duplex(4096);
        let (server, (modern, list), legacy_server, legacy) = tokio::join!(
            adapter().serve(adapter_io),
            discover_and_list_tools(modern_io),
            adapter().serve(legacy_adapter_io),
            ().serve(legacy_io),
        );
        let legacy = legacy.unwrap();
        assert_eq!(list.result_type, Some(ResultType::COMPLETE));
        assert_eq!(list.ttl_ms, Some(0));
        assert_eq!(list.cache_scope, Some(rmcp::model::CacheScope::Private));
        assert_eq!(legacy.list_tools(None).await.unwrap().result_type, None);
        for (result, expected) in [
            (
                modern.call_tool(call()).await.unwrap(),
                Some(ResultType::COMPLETE),
            ),
            (legacy.call_tool(call()).await.unwrap(), None),
        ] {
            assert_eq!(result.result_type, expected);
            assert_eq!(result.is_error, Some(true));
            assert_eq!(result.content[0].as_text().unwrap().text, "test error");
        }
        modern.cancel().await.unwrap();
        legacy.cancel().await.unwrap();
        server.unwrap().cancel().await.unwrap();
        legacy_server.unwrap().cancel().await.unwrap();
        broker.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn stalled_request_returns_an_error_and_next_request_can_succeed() {
        let path =
            std::env::temp_dir().join(format!("browser-mcp-pending-{}.json", std::process::id()));
        let config = Arc::new(
            Cli::try_parse_from(["browser-mcp", "--headless=true"])
                .unwrap()
                .config,
        );
        let mut proxy = BrowserProxy::new(config, OwnershipPersistence::open(path).unwrap())
            .await
            .unwrap();
        proxy.operation_timeout = Duration::from_millis(10);
        *proxy.catalog.future.lock().await = Some(futures_util::future::pending().boxed().shared());
        let connection = Connection {
            proxy: proxy.clone(),
            workspace: PathBuf::from("/"),
            compact: true,
            lifecycle: Arc::default(),
        };
        let (server_io, client_io) = tokio::io::duplex(4096);
        let (server, client) = tokio::join!(connection.serve(server_io), ().serve(client_io));
        let server = server.unwrap();
        let client = client.unwrap();
        let mut request = CallToolRequestParams::new("dispatch");
        request.meta = Some(session_meta("session-a"));
        let result = timeout(Duration::from_secs(1), client.call_tool(request))
            .await
            .expect("stalled catalog kept the request open")
            .unwrap();
        assert!(result.is_error.unwrap_or(false));
        assert!(
            result.content[0]
                .as_text()
                .unwrap()
                .text
                .contains("deadline")
        );
        *proxy.catalog.future.lock().await = Some(
            async {
                Ok(Arc::new(super::super::ToolCatalog {
                    tools: Vec::new(),
                    page_scoped: Default::default(),
                }))
            }
            .boxed()
            .shared(),
        );
        let mut request = CallToolRequestParams::new("help");
        request.meta = Some(session_meta("session-a"));
        let result = client.call_tool(request).await.unwrap();
        assert!(!result.is_error.unwrap_or(false));
        client.cancel().await.unwrap();
        server.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn tool_list_carries_required_cache_fields() {
        let path = std::env::temp_dir().join(format!(
            "browser-mcp-list-cache-{}.json",
            std::process::id()
        ));
        let config = Arc::new(
            Cli::try_parse_from(["browser-mcp", "--headless=true"])
                .unwrap()
                .config,
        );
        let proxy = BrowserProxy::new(config, OwnershipPersistence::open(path).unwrap())
            .await
            .unwrap();
        let connection = Connection {
            proxy,
            workspace: PathBuf::from("/"),
            compact: true,
            lifecycle: Arc::default(),
        };
        let (server_io, client_io) = tokio::io::duplex(4096);
        let (server, (client, result)) = tokio::join!(
            connection.serve(server_io),
            discover_and_list_tools(client_io)
        );
        let server = server.unwrap();
        assert_eq!(result.ttl_ms, Some(0));
        assert_eq!(result.cache_scope, Some(CacheScope::Private));
        client.cancel().await.unwrap();
        server.cancel().await.unwrap();
    }

    async fn discover_and_list_tools(
        stream: tokio::io::DuplexStream,
    ) -> (RunningService<RoleClient, ()>, ListToolsResult) {
        use rmcp::{ClientLifecycleMode, ClientServiceExt, model::ProtocolVersion};

        let client = ()
            .serve_with_lifecycle(
                stream,
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                },
            )
            .await
            .unwrap();
        // The server finishes discovery only after the first versioned request.
        let tools = client.list_tools(None).await.unwrap();
        (client, tools)
    }

    #[tokio::test]
    async fn adapter_preserves_host_metadata_and_cancellation() {
        struct PendingBroker(tokio::sync::mpsc::UnboundedSender<RequestContext<rmcp::RoleServer>>);
        impl ServerHandler for PendingBroker {
            fn get_info(&self) -> ServerConfig {
                browser_server_info()
            }

            async fn call_tool(
                &self,
                _request: CallToolRequestParams,
                context: RequestContext<rmcp::RoleServer>,
            ) -> Result<CallToolResponse, rmcp::ErrorData> {
                let cancellation = context.ct.clone();
                self.0.send(context).unwrap();
                cancellation.cancelled().await;
                Ok(CallToolResult::error(vec![ContentBlock::text("cancelled")]).into())
            }
        }

        let (started, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let (server_io, client_io) = tokio::io::duplex(4096);
        let (broker, client) =
            tokio::join!(PendingBroker(started).serve(server_io), ().serve(client_io));
        let broker = broker.unwrap();
        let adapter = Adapter {
            paths: RuntimePaths {
                socket: PathBuf::new(),
                lock: PathBuf::new(),
            },
            workspace: PathBuf::from("/"),
            legacy_secrets: None,
            direct_tools: false,
            config: Cli::try_parse_from(["browser-mcp", "--headless=true"])
                .unwrap()
                .config,
            broker: Mutex::new(Some(Arc::new(client.unwrap()))),
        };
        let (server_io, client_io) = tokio::io::duplex(4096);
        let (adapter, client) = tokio::join!(adapter.serve(server_io), ().serve(client_io));
        let adapter = adapter.unwrap();
        let client = client.unwrap();
        let request = client
            .send_cancellable_request(
                ClientRequest::CallToolRequest(CallToolRequest::new(CallToolRequestParams::new(
                    "pending",
                ))),
                PeerRequestOptions::no_options().with_meta(session_meta("session-a")),
            )
            .await
            .unwrap();
        let dispatched = timeout(Duration::from_secs(1), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            dispatched.meta.get(SESSION_META_KEY),
            Some(&json!("session-a"))
        );
        request.cancel(Some("caller stopped".into())).await.unwrap();
        timeout(Duration::from_secs(1), dispatched.ct.cancelled())
            .await
            .expect("broker did not receive cancellation");
        client.cancel().await.unwrap();
        adapter.cancel().await.unwrap();
        broker.cancel().await.unwrap();
    }

    #[test]
    fn legacy_session_id_is_removed_and_unattributed_calls_are_rejected() {
        let request = CallToolRequestParams::new("list_pages").with_arguments(
            json!({(SESSION_KEY): "session-a"})
                .as_object()
                .expect("request arguments")
                .clone(),
        );
        let (id, request) =
            route_request(request, &RequestMetaObject::default()).expect("route OpenCode request");
        assert_eq!(id, "opencode:session-a");
        assert!(
            request
                .arguments
                .is_some_and(|arguments| !arguments.contains_key(SESSION_KEY))
        );
        assert!(
            route_request(
                CallToolRequestParams::new("list_pages"),
                &RequestMetaObject::default()
            )
            .unwrap_err()
            .to_string()
            .contains("missing host session identity")
        );
    }

    #[test]
    fn host_metadata_routes_without_plugin_injection_and_rejects_conflicts() {
        for injected in [json!({}), json!({(SESSION_KEY): "session-a"})] {
            let (id, request) = route_request(
                CallToolRequestParams::new("dispatch")
                    .with_arguments(injected.as_object().unwrap().clone()),
                &session_meta("session-a"),
            )
            .unwrap();
            assert_eq!(id, "opencode:session-a");
            assert!(request.arguments.unwrap().is_empty());
        }
        for arguments in [
            json!({(SESSION_KEY): "another-session"}),
            json!({(SESSION_KEY): null}),
            json!({(CODEX_SESSION_KEY): "session-a"}),
        ] {
            assert!(
                route_request(
                    CallToolRequestParams::new("dispatch")
                        .with_arguments(arguments.as_object().unwrap().clone()),
                    &session_meta("session-a"),
                )
                .is_err()
            );
        }
        for id in [
            Value::Null,
            json!(42),
            json!(""),
            json!("x".repeat(MAX_SESSION_ID_BYTES)),
        ] {
            assert!(
                route_request(CallToolRequestParams::new("dispatch"), &session_meta(id)).is_err()
            );
        }
    }

    #[test]
    fn agent_session_namespaces_do_not_collide_or_allow_ambiguous_routing() {
        let request = CallToolRequestParams::new("help").with_arguments(
            json!({(CODEX_SESSION_KEY): "session-a"})
                .as_object()
                .unwrap()
                .clone(),
        );
        let (id, request) = route_request(request, &RequestMetaObject::default()).unwrap();
        assert_eq!(id, "codex:session-a");
        assert!(request.arguments.unwrap().is_empty());
        for arguments in [
            json!({(CODEX_SESSION_KEY): "session-a", (SESSION_KEY): "session-a"}),
            json!({(CODEX_SESSION_KEY): null}),
            json!({(CODEX_SESSION_KEY): ""}),
        ] {
            assert!(
                route_request(
                    CallToolRequestParams::new("help")
                        .with_arguments(arguments.as_object().unwrap().clone()),
                    &RequestMetaObject::default(),
                )
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn release_handshakes_preserve_existing_wire_formats() {
        let config = Cli::try_parse_from(["browser-mcp", "--headless=true"])
            .unwrap()
            .config;
        let config_bytes = serde_json::to_vec(&config).unwrap();
        for (client, header) in [
            (SessionClient::OpenCode, &[1][..]),
            (SessionClient::Codex, &[5, 1, 1][..]),
        ] {
            let mut fixture = b"opencode-browser-mcp\0v5\n".to_vec();
            fixture.extend_from_slice(header);
            fixture.extend_from_slice(&[0, 0, 0, 4]);
            fixture.extend_from_slice(b"same");
            fixture.extend_from_slice(&(config_bytes.len() as u32).to_be_bytes());
            fixture.extend_from_slice(&config_bytes);

            let (mut writer, mut reader) = UnixStream::pair().unwrap();
            write_handshake(
                &mut writer,
                &HandshakeRequest::Release {
                    session_id: "same".to_owned(),
                    client,
                    config: config.clone(),
                },
            )
            .await
            .unwrap();
            let mut actual = vec![0; fixture.len()];
            reader.read_exact(&mut actual).await.unwrap();
            assert_eq!(actual, fixture);

            let (mut writer, mut reader) = UnixStream::pair().unwrap();
            writer.write_all(&fixture).await.unwrap();
            let HandshakeRequest::Release {
                session_id,
                client: actual_client,
                config: actual_config,
            } = read_handshake(&mut reader).await.unwrap()
            else {
                panic!("expected release")
            };
            assert_eq!(session_id, "same");
            assert_eq!(actual_client, client);
            assert_eq!(actual_config, config);
        }
        for flags in [[0, 0], [0, 1], [1, 0], [2, 1]] {
            let (mut writer, mut reader) = UnixStream::pair().unwrap();
            writer.write_all(HANDSHAKE_MAGIC).await.unwrap();
            writer.write_u8(CODEX_RELEASE_HANDSHAKE).await.unwrap();
            writer.write_all(&flags).await.unwrap();
            assert!(read_handshake(&mut reader).await.is_err());
        }
    }

    #[test]
    fn compact_interface_validates_and_expands_dispatch() {
        let tools = [Tool::new(
            "navigate_page",
            "Navigate",
            json!({"type": "object", "properties": {"url": {"type": "string"}}})
                .as_object()
                .unwrap()
                .clone(),
        )];
        assert_eq!(
            compact_tools()
                .iter()
                .map(|tool| tool.name.as_ref())
                .collect::<Vec<_>>(),
            ["dispatch", "help"]
        );
        let request = CallToolRequestParams::new("dispatch")
            .with_arguments(
                json!({"action": "navigate_page", "arguments": {"url": "https://example.com"}})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .with_request_state("state-a");
        let expanded = expand_dispatch(request, &tools).unwrap();
        assert_eq!(expanded.name, "navigate_page");
        assert_eq!(expanded.arguments.unwrap()["url"], "https://example.com");
        assert_eq!(expanded.request_state.as_deref(), Some("state-a"));
        for arguments in [
            json!({}),
            json!({"action": "missing"}),
            json!({"action": "navigate_page", "arguments": []}),
            json!({"action": "navigate_page", "arguments": {(SESSION_KEY): "forged"}}),
            json!({"action": "navigate_page", "arguments": {(CODEX_SESSION_KEY): "forged"}}),
        ] {
            let request = CallToolRequestParams::new("dispatch")
                .with_arguments(arguments.as_object().unwrap().clone());
            assert!(expand_dispatch(request, &tools).is_err());
        }
        let misplaced = CallToolRequestParams::new("dispatch").with_arguments(
            json!({"action": "navigate_page", "url": "https://example.com"})
                .as_object()
                .unwrap()
                .clone(),
        );
        assert!(
            expand_dispatch(misplaced, &tools)
                .unwrap_err()
                .to_string()
                .contains("must be nested under \"arguments\"")
        );
    }

    #[test]
    fn compact_help_lists_and_loads_tool_definitions() {
        let tools = [Tool::new(
            "navigate_page",
            "Navigate",
            json!({"type": "object", "properties": {"url": {"type": "string"}}})
                .as_object()
                .unwrap()
                .clone(),
        )];
        let listed = compact_help(CallToolRequestParams::new("help"), &tools).unwrap();
        assert!(
            listed.content[0]
                .as_text()
                .unwrap()
                .text
                .contains("navigate_page")
        );
        let detailed = compact_help(
            CallToolRequestParams::new("help").with_arguments(
                json!({"action": "navigate_page"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
            &tools,
        )
        .unwrap();
        let text = &detailed.content[0].as_text().unwrap().text;
        assert!(text.starts_with("navigate_page(url?: string)"));
        let definition: Value =
            serde_json::from_str(text.lines().last().unwrap()).expect("compact argument schema");
        assert_eq!(definition["properties"]["url"]["type"], "string");
        assert!(!text.contains("inputSchema"));
    }

    #[tokio::test]
    async fn closing_a_connection_waits_for_active_calls_and_rejects_new_ones() {
        let lifecycle = Arc::new(ConnectionLifecycle::default());
        let lease = lifecycle.enter().expect("enter open connection");
        let closing = tokio::spawn({
            let lifecycle = lifecycle.clone();
            async move { lifecycle.close_and_wait().await }
        });
        tokio::task::yield_now().await;
        assert!(lifecycle.enter().is_none());
        assert!(!closing.is_finished());
        drop(lease);
        timeout(Duration::from_secs(1), closing)
            .await
            .expect("connection close timed out")
            .expect("connection close task failed");
    }

    #[tokio::test]
    async fn versioned_connect_accepts_compatible_adapters_and_restarts_for_newer_ones() {
        let config = Cli::try_parse_from(["browser-mcp", "--headless=true"])
            .expect("parse test configuration")
            .config;
        let broker_version = Version::parse("2.0.0").unwrap();
        for (adapter, restarting) in [
            ("1.9.9", false),
            ("2.0.0-alpha.1", false),
            ("2.0.0", false),
            ("2.0.0+build.1", false),
            ("2.0.1", true),
        ] {
            let adapter_version = Version::parse(adapter).unwrap();
            let (mut client, mut server) = UnixStream::pair().expect("create broker socket pair");
            let server_config = config.clone();
            let server_version = broker_version.clone();
            let serving = tokio::spawn(async move {
                server_handshake(&mut server, &server_config, &server_version).await
            });
            let response =
                client_handshake(&mut client, false, &config, Some(&adapter_version), None)
                    .await
                    .expect("negotiate versioned connection");
            let request = serving
                .await
                .expect("join broker handshake")
                .expect("serve broker handshake");
            if restarting {
                assert_eq!(response, ConnectResponse::Restarting);
                assert!(request.is_none());
            } else {
                assert_eq!(response, ConnectResponse::Accepted);
                assert!(matches!(
                    request,
                    Some(HandshakeRequest::Connect { version, .. })
                        if version == Some(adapter_version)
                ));
            }
        }
    }

    #[tokio::test]
    async fn versioned_connect_distinguishes_legacy_disconnects() {
        let config = Cli::try_parse_from(["browser-mcp", "--headless=true"])
            .expect("parse test configuration")
            .config;
        let (mut client, mut server) = UnixStream::pair().expect("create broker socket pair");
        let serving = tokio::spawn(async move {
            let mut magic = [0; HANDSHAKE_MAGIC.len()];
            server
                .read_exact(&mut magic)
                .await
                .expect("read handshake magic");
            assert_eq!(magic, HANDSHAKE_MAGIC);
            assert_eq!(
                server.read_u8().await.expect("read handshake kind"),
                VERSIONED_CONNECT_HANDSHAKE
            );
        });
        assert_eq!(
            client_handshake(
                &mut client,
                false,
                &config,
                Some(&Version::new(2, 0, 0)),
                None
            )
            .await
            .expect("detect legacy broker"),
            ConnectResponse::Legacy
        );
        serving.await.expect("join legacy broker");
    }

    #[tokio::test]
    async fn workspace_handshake_preserves_the_adapter_project() -> Result<()> {
        let config = Cli::try_parse_from(["browser-mcp", "--headless=true"])?.config;
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (mut client, mut server) = UnixStream::pair()?;
        let (response, request) = tokio::join!(
            client_handshake(
                &mut client,
                true,
                &config,
                Some(&PACKAGE_VERSION),
                Some(workspace)
            ),
            server_handshake(&mut server, &config, &PACKAGE_VERSION),
        );
        assert_eq!(response?, ConnectResponse::Accepted);
        assert!(matches!(
            request?,
            Some(HandshakeRequest::Connect { direct_tools: true, workspace: Some(path), .. })
                if path == workspace
        ));
        Ok(())
    }

    #[tokio::test]
    async fn removed_workspace_is_rejected_without_triggering_legacy_upgrade() -> Result<()> {
        let config = Cli::try_parse_from(["browser-mcp", "--headless=true"])?.config;
        let path = Path::new("/dev/null").join("removed-workspace");
        let (mut client, mut server) = UnixStream::pair()?;
        let (response, request) = tokio::join!(
            client_handshake(
                &mut client,
                true,
                &config,
                Some(&PACKAGE_VERSION),
                Some(&path)
            ),
            server_handshake(&mut server, &config, &PACKAGE_VERSION),
        );
        assert!(response.unwrap_err().to_string().contains("workspace"));
        assert!(matches!(request, Err(error) if error.to_string().contains("workspace")));
        Ok(())
    }

    #[tokio::test]
    async fn release_accepts_the_legacy_relative_secrets_spelling() -> Result<()> {
        let mut legacy = Cli::try_parse_from(["browser-mcp", "--headless=true"])?.config;
        legacy.secrets_file = Some(PathBuf::from("./secrets.json"));
        let mut resolved = legacy.clone();
        resolve_secrets_file(&mut resolved, &std::env::current_dir()?)?;
        assert_eq!(
            legacy.secrets_file.as_deref().unwrap().as_os_str(),
            "./secrets.json"
        );
        let (mut client, mut server) = UnixStream::pair()?;
        write_handshake(
            &mut client,
            &HandshakeRequest::Release {
                session_id: "session".into(),
                client: SessionClient::OpenCode,
                config: legacy,
            },
        )
        .await?;
        assert!(matches!(
            server_handshake(&mut server, &resolved, &PACKAGE_VERSION).await?,
            Some(HandshakeRequest::Release { .. })
        ));
        Ok(())
    }
}
