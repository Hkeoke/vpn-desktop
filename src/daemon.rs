use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use tempfile::{NamedTempFile, TempDir};

use crate::ipc::{
    Ack, ClientMessage, ConnectRequest, ErrorCode, ErrorMessage, HealthStatus, HelloOk,
    HelperHealthItem, HelperHealthReport, LogEntry, LogStream, ServerMessage, SessionSnapshot,
    VpnPhase, DEFAULT_SOCKET_PATH, PROTOCOL_VERSION,
};

const LISTEN_FDS_START: RawFd = 3;
const MAX_LOG_LINES: usize = 1000;

static TERM_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    TERM_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            handle_shutdown_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            handle_shutdown_signal as *const () as libc::sighandler_t,
        );
    }
}

struct SharedState {
    snapshot: Mutex<SessionSnapshot>,
    logs: Mutex<Vec<LogEntry>>,
    clients: Mutex<HashMap<u64, Sender<ServerMessage>>>,
    next_log_seq: AtomicU64,
}

impl SharedState {
    fn new() -> Self {
        Self {
            snapshot: Mutex::new(SessionSnapshot::idle()),
            logs: Mutex::new(Vec::new()),
            clients: Mutex::new(HashMap::new()),
            next_log_seq: AtomicU64::new(1),
        }
    }

    fn snapshot(&self) -> SessionSnapshot {
        self.snapshot
            .lock()
            .expect("snapshot mutex poisoned")
            .clone()
    }

    fn logs_tail(&self, requested: usize) -> Vec<LogEntry> {
        let logs = self.logs.lock().expect("logs mutex poisoned");
        let count = requested.min(logs.len());
        logs[logs.len().saturating_sub(count)..].to_vec()
    }

    fn register_client(&self, client_id: u64, tx: Sender<ServerMessage>) {
        self.clients
            .lock()
            .expect("clients mutex poisoned")
            .insert(client_id, tx);
    }

    fn unregister_client(&self, client_id: u64) {
        self.clients
            .lock()
            .expect("clients mutex poisoned")
            .remove(&client_id);
    }

    fn broadcast(&self, message: ServerMessage) {
        let clients: Vec<(u64, Sender<ServerMessage>)> = self
            .clients
            .lock()
            .expect("clients mutex poisoned")
            .iter()
            .map(|(id, tx)| (*id, tx.clone()))
            .collect();

        let mut stale = Vec::new();

        for (client_id, tx) in clients {
            if tx.send(message.clone()).is_err() {
                stale.push(client_id);
            }
        }

        if !stale.is_empty() {
            let mut guard = self.clients.lock().expect("clients mutex poisoned");
            for client_id in stale {
                guard.remove(&client_id);
            }
        }
    }

    fn set_snapshot(&self, snapshot: SessionSnapshot) {
        *self.snapshot.lock().expect("snapshot mutex poisoned") = snapshot;
    }

    fn set_phase(
        &self,
        phase: VpnPhase,
        active_profile_name: Option<String>,
        active_proxy_name: Option<String>,
        pid: Option<u32>,
        started_at_unix_ms: Option<u64>,
        last_error: Option<String>,
    ) {
        let snapshot = SessionSnapshot {
            phase,
            active_profile_name,
            active_proxy_name,
            pid,
            started_at_unix_ms,
            last_error,
            last_log_seq: self.last_log_seq(),
        };

        self.set_snapshot(snapshot.clone());
        self.broadcast(ServerMessage::StateChanged(snapshot));
    }

    fn append_log(&self, stream: LogStream, line: impl Into<String>) {
        let entry = LogEntry::new(self.next_log_seq(), stream, line);

        {
            let mut logs = self.logs.lock().expect("logs mutex poisoned");
            logs.push(entry.clone());
            if logs.len() > MAX_LOG_LINES {
                let overflow = logs.len() - MAX_LOG_LINES;
                logs.drain(0..overflow);
            }
        }

        {
            let mut snapshot = self.snapshot.lock().expect("snapshot mutex poisoned");
            snapshot.last_log_seq = entry.seq;
        }

        self.broadcast(ServerMessage::Log(entry));
    }

    fn next_log_seq(&self) -> u64 {
        self.next_log_seq.fetch_add(1, Ordering::Relaxed)
    }

    fn last_log_seq(&self) -> u64 {
        self.next_log_seq.load(Ordering::Relaxed).saturating_sub(1)
    }
}

enum SessionBackend {
    OpenVpn {
        child: Child,
        _runtime_dir: TempDir,
        _vpn_auth_file: NamedTempFile,
        _proxy_auth_file: Option<NamedTempFile>,
    },
    ProxyTun {
        handle: crate::proxy_tun::ProxyTunHandle,
    },
}

struct SessionRuntime {
    session_id: u64,
    backend: SessionBackend,
    profile_name: String,
    proxy_name: Option<String>,
    pid: u32,
    started_at_unix_ms: u64,
}

enum ManagerCommand {
    Connect(ConnectRequest),
    Disconnect,
    Shutdown(Sender<()>),
    ProcessConnected(u64),
    ProcessReconnecting(u64, String),
    ProcessExited(u64, Result<()>),
}

pub fn run() -> Result<()> {
    TERM_REQUESTED.store(false, Ordering::SeqCst);
    install_signal_handlers();
    crate::proxy_tun::cleanup_stale_network_state();

    let shared = Arc::new(SharedState::new());
    let (manager_tx, manager_rx) = unbounded::<ManagerCommand>();

    {
        let shared = Arc::clone(&shared);
        let manager_tx = manager_tx.clone();
        thread::Builder::new()
            .name("vpn-desktopd-manager".into())
            .spawn(move || manager_loop(shared, manager_rx, manager_tx))
            .context("no se pudo arrancar el manager")?;
    }

    let listener = bind_listener().context("no se pudo preparar el socket del daemon")?;
    shared.append_log(
        LogStream::Internal,
        "vpn-desktopd listo para recibir conexiones",
    );

    {
        let shutdown_mgr_tx = manager_tx.clone();
        thread::Builder::new()
            .name("vpn-desktopd-signals".into())
            .spawn(move || {
                while !TERM_REQUESTED.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(200));
                }
                let (done_tx, done_rx) = unbounded::<()>();
                let _ = shutdown_mgr_tx.send(ManagerCommand::Shutdown(done_tx));
                let _ = done_rx.recv_timeout(Duration::from_secs(6));
                let _ = UnixStream::connect(DEFAULT_SOCKET_PATH);
            })
            .ok();
    }

    let next_client_id = Arc::new(AtomicU64::new(1));

    for incoming in listener.incoming() {
        if TERM_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        match incoming {
            Ok(stream) => {
                let client_id = next_client_id.fetch_add(1, Ordering::Relaxed);
                let shared = Arc::clone(&shared);
                let manager_tx = manager_tx.clone();

                thread::Builder::new()
                    .name(format!("vpn-desktopd-client-{client_id}"))
                    .spawn(move || {
                        if let Err(err) = handle_client(client_id, stream, shared, manager_tx) {
                            eprintln!("[vpn-desktopd] error en cliente {client_id}: {err:#}");
                        }
                    })
                    .ok();
            }
            Err(err) => {
                eprintln!("[vpn-desktopd] error aceptando conexión: {err}");
                thread::sleep(Duration::from_millis(200));
            }
        }
    }

    Ok(())
}

fn bind_listener() -> Result<UnixListener> {
    if let Some(listener) = try_listener_from_systemd_socket()? {
        return Ok(listener);
    }

    let socket_path = Path::new(DEFAULT_SOCKET_PATH);

    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("no se pudo crear '{}'", parent.display()))?;
    }

    if socket_path.exists() {
        fs::remove_file(socket_path)
            .with_context(|| format!("no se pudo eliminar '{}'", socket_path.display()))?;
    }

    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("no se pudo hacer bind en '{}'", socket_path.display()))?;

    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o660)).with_context(|| {
        format!(
            "no se pudieron ajustar permisos en '{}'",
            socket_path.display()
        )
    })?;

    Ok(listener)
}

fn try_listener_from_systemd_socket() -> Result<Option<UnixListener>> {
    let listen_pid = std::env::var("LISTEN_PID").ok();
    let listen_fds = std::env::var("LISTEN_FDS").ok();

    let current_pid = std::process::id().to_string();

    if listen_pid.as_deref() != Some(current_pid.as_str()) {
        return Ok(None);
    }

    let fds: i32 = match listen_fds {
        Some(value) => value
            .parse()
            .map_err(|e| anyhow!("LISTEN_FDS inválido: {e}"))?,
        None => return Ok(None),
    };

    if fds < 1 {
        return Ok(None);
    }

    let listener = unsafe { UnixListener::from_raw_fd(LISTEN_FDS_START) };
    Ok(Some(listener))
}

fn handle_client(
    client_id: u64,
    stream: UnixStream,
    shared: Arc<SharedState>,
    manager_tx: Sender<ManagerCommand>,
) -> Result<()> {
    let (server_tx, server_rx) = unbounded::<ServerMessage>();
    shared.register_client(client_id, server_tx.clone());

    let writer_stream = stream
        .try_clone()
        .context("no se pudo clonar el stream del cliente")?;

    let writer_handle = thread::Builder::new()
        .name(format!("vpn-desktopd-writer-{client_id}"))
        .spawn(move || client_writer_loop(writer_stream, server_rx))
        .context("no se pudo arrancar el writer del cliente")?;

    let mut reader = BufReader::new(stream);

    loop {
        let mut line = String::new();
        let bytes = reader
            .read_line(&mut line)
            .context("fallo leyendo del cliente")?;

        if bytes == 0 {
            break;
        }

        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let message: ClientMessage =
            serde_json::from_str(line).with_context(|| format!("JSON inválido: {line}"))?;

        match message {
            ClientMessage::Hello(request) => {
                if request.protocol_version != PROTOCOL_VERSION {
                    let _ = server_tx.send(ServerMessage::Error(ErrorMessage {
                        code: ErrorCode::InvalidProtocol,
                        message: format!(
                            "Versión de protocolo no soportada: {} (esperada {})",
                            request.protocol_version, PROTOCOL_VERSION
                        ),
                    }));
                    continue;
                }

                let snapshot = shared.snapshot();
                let logs_tail = shared.logs_tail(request.want_logs_tail);

                let _ = server_tx.send(ServerMessage::HelloOk(HelloOk {
                    protocol_version: PROTOCOL_VERSION,
                    snapshot,
                    logs_tail,
                }));
            }
            ClientMessage::GetStatus => {
                let _ = server_tx.send(ServerMessage::Snapshot(shared.snapshot()));
            }
            ClientMessage::Connect(request) => {
                manager_tx
                    .send(ManagerCommand::Connect(request))
                    .context("no se pudo enviar connect al manager")?;

                let _ = server_tx.send(ServerMessage::Ack(Ack {
                    request: "connect".into(),
                    message: Some("Solicitud de conexión enviada".into()),
                }));
            }
            ClientMessage::Disconnect => {
                manager_tx
                    .send(ManagerCommand::Disconnect)
                    .context("no se pudo enviar disconnect al manager")?;

                let _ = server_tx.send(ServerMessage::Ack(Ack {
                    request: "disconnect".into(),
                    message: Some("Solicitud de desconexión enviada".into()),
                }));
            }
            ClientMessage::Ping => {
                let _ = server_tx.send(ServerMessage::Pong);
            }
            ClientMessage::GetHealth => {
                let _ = server_tx.send(ServerMessage::Health(collect_helper_health_report()));
            }
            ClientMessage::GetLogs { from_seq, limit } => {
                let logs = shared.logs_tail(limit.unwrap_or(200));
                let filtered = if let Some(seq) = from_seq {
                    logs.into_iter().filter(|entry| entry.seq >= seq).collect()
                } else {
                    logs
                };

                let _ = server_tx.send(ServerMessage::Logs { entries: filtered });
            }
        }
    }

    shared.unregister_client(client_id);
    drop(server_tx);
    let _ = writer_handle.join();
    Ok(())
}

fn client_writer_loop(stream: UnixStream, rx: Receiver<ServerMessage>) {
    let mut writer = stream;

    while let Ok(message) = rx.recv() {
        let serialized = match serde_json::to_string(&message) {
            Ok(value) => value,
            Err(_) => continue,
        };

        if writer.write_all(serialized.as_bytes()).is_err() {
            break;
        }
        if writer.write_all(b"\n").is_err() {
            break;
        }
        if writer.flush().is_err() {
            break;
        }
    }
}

fn manager_loop(
    shared: Arc<SharedState>,
    cmd_rx: Receiver<ManagerCommand>,
    manager_tx: Sender<ManagerCommand>,
) {
    let mut session: Option<SessionRuntime> = None;
    let mut next_session_id: u64 = 1;

    loop {
        if let Some(runtime) = session.as_mut() {
            let sid = runtime.session_id;
            if let SessionBackend::OpenVpn { child, .. } = &mut runtime.backend {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let result = if status.success() {
                            Ok(())
                        } else {
                            Err(anyhow!("openvpn terminó con estado {}", status))
                        };
                        let _ = manager_tx.send(ManagerCommand::ProcessExited(sid, result));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let _ = manager_tx.send(ManagerCommand::ProcessExited(
                            sid,
                            Err(anyhow!("falló try_wait(): {err}")),
                        ));
                    }
                }
            }
        }

        match cmd_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(ManagerCommand::Connect(request)) => {
                if session.is_some() {
                    shared.append_log(
                        LogStream::Internal,
                        "Ya existe una sesión activa; ignorando nueva conexión",
                    );
                    shared.broadcast(ServerMessage::Error(ErrorMessage {
                        code: ErrorCode::Busy,
                        message: "Ya existe una sesión activa".into(),
                    }));
                    continue;
                }

                let sid = next_session_id;
                next_session_id = next_session_id.wrapping_add(1);

                if request.proxy_only {
                    let Some(proxy_cfg) = request.proxy.clone() else {
                        let msg = "Modo Solo Proxy requiere un proxy seleccionado.".to_string();
                        shared.append_log(LogStream::Internal, msg.clone());
                        shared.set_phase(VpnPhase::Failed, None, None, None, None, Some(msg));
                        continue;
                    };

                    shared.append_log(
                        LogStream::Internal,
                        format!(
                            "Iniciando túnel TUN en modo Solo Proxy usando '{}' ({}:{})",
                            proxy_cfg.name, proxy_cfg.host, proxy_cfg.port
                        ),
                    );
                    shared.set_phase(
                        VpnPhase::Connecting,
                        Some(request.profile_name.clone()),
                        Some(proxy_cfg.name.clone()),
                        None,
                        None,
                        None,
                    );

                    match spawn_proxy_only_session(
                        sid,
                        &request,
                        proxy_cfg,
                        Arc::clone(&shared),
                        manager_tx.clone(),
                    ) {
                        Ok(runtime) => {
                            shared.set_phase(
                                VpnPhase::Connecting,
                                Some(runtime.profile_name.clone()),
                                runtime.proxy_name.clone(),
                                Some(runtime.pid),
                                Some(runtime.started_at_unix_ms),
                                None,
                            );
                            session = Some(runtime);
                        }
                        Err(err) => {
                            let msg = format!("No se pudo iniciar modo Solo Proxy: {err:#}");
                            shared.append_log(LogStream::Internal, msg.clone());
                            shared.set_phase(VpnPhase::Failed, None, None, None, None, Some(msg));
                        }
                    }
                } else {
                    shared.append_log(
                        LogStream::Internal,
                        format!("Iniciando OpenVPN para '{}'", request.profile_name),
                    );
                    shared.set_phase(
                        VpnPhase::Connecting,
                        Some(request.profile_name.clone()),
                        request.proxy.as_ref().map(|p| p.name.clone()),
                        None,
                        None,
                        None,
                    );

                    match spawn_openvpn(sid, &request, Arc::clone(&shared), manager_tx.clone()) {
                        Ok(runtime) => {
                            shared.set_phase(
                                VpnPhase::Connecting,
                                Some(runtime.profile_name.clone()),
                                runtime.proxy_name.clone(),
                                Some(runtime.pid),
                                Some(runtime.started_at_unix_ms),
                                None,
                            );
                            session = Some(runtime);
                        }
                        Err(err) => {
                            let msg = format!("No se pudo lanzar OpenVPN: {err:#}");
                            shared.append_log(LogStream::Internal, msg.clone());
                            shared.set_phase(VpnPhase::Failed, None, None, None, None, Some(msg));
                        }
                    }
                }
            }
            Ok(ManagerCommand::Disconnect) => {
                if let Some(runtime) = session.take() {
                    shared.append_log(LogStream::Internal, "Solicitando desconexión");
                    shared.set_phase(
                        VpnPhase::Disconnecting,
                        Some(runtime.profile_name.clone()),
                        runtime.proxy_name.clone(),
                        Some(runtime.pid),
                        Some(runtime.started_at_unix_ms),
                        None,
                    );

                    match runtime.backend {
                        SessionBackend::OpenVpn { mut child, .. } => {
                            match stop_openvpn(&mut child, runtime.pid, Arc::clone(&shared)) {
                                Ok(()) => {
                                    shared.append_log(LogStream::Internal, "VPN desconectada");
                                    shared.set_phase(VpnPhase::Idle, None, None, None, None, None);
                                }
                                Err(err) => {
                                    let msg = format!("Error al detener OpenVPN: {err:#}");
                                    shared.append_log(LogStream::Internal, msg.clone());
                                    shared.set_phase(
                                        VpnPhase::Failed,
                                        Some(runtime.profile_name),
                                        runtime.proxy_name,
                                        None,
                                        None,
                                        Some(msg),
                                    );
                                }
                            }
                        }
                        SessionBackend::ProxyTun { mut handle } => {
                            let shared_for_log = Arc::clone(&shared);
                            let log_cb: crate::proxy_tun::LogCallback =
                                Arc::new(move |stream, line| {
                                    shared_for_log.append_log(stream, line);
                                });
                            handle.stop(&log_cb);
                            shared.append_log(LogStream::Internal, "Modo Solo Proxy desconectado");
                            shared.set_phase(VpnPhase::Idle, None, None, None, None, None);
                        }
                    }
                } else {
                    shared.append_log(LogStream::Internal, "No hay sesión activa");
                    shared.broadcast(ServerMessage::Snapshot(shared.snapshot()));
                }
            }
            Ok(ManagerCommand::Shutdown(done_tx)) => {
                if let Some(runtime) = session.take() {
                    shared.append_log(
                        LogStream::Internal,
                        "Deteniendo sesión activa por cierre del servicio...",
                    );
                    match runtime.backend {
                        SessionBackend::OpenVpn { mut child, .. } => {
                            let _ = stop_openvpn(&mut child, runtime.pid, Arc::clone(&shared));
                        }
                        SessionBackend::ProxyTun { mut handle } => {
                            let shared_for_log = Arc::clone(&shared);
                            let log_cb: crate::proxy_tun::LogCallback =
                                Arc::new(move |stream, line| {
                                    shared_for_log.append_log(stream, line);
                                });
                            handle.stop(&log_cb);
                        }
                    }
                    shared.set_phase(VpnPhase::Idle, None, None, None, None, None);
                }
                let _ = done_tx.send(());
                break;
            }
            Ok(ManagerCommand::ProcessConnected(sid)) => {
                if let Some(runtime) = session.as_ref() {
                    if runtime.session_id == sid {
                        shared.set_phase(
                            VpnPhase::Connected,
                            Some(runtime.profile_name.clone()),
                            runtime.proxy_name.clone(),
                            Some(runtime.pid),
                            Some(runtime.started_at_unix_ms),
                            None,
                        );
                    }
                }
            }
            Ok(ManagerCommand::ProcessReconnecting(sid, reason)) => {
                if let Some(runtime) = session.as_ref() {
                    if runtime.session_id == sid {
                        shared.append_log(
                            LogStream::Internal,
                            format!(
                                "OpenVPN en proceso de reconexión ({reason}). Actualizando estado..."
                            ),
                        );
                        shared.set_phase(
                            VpnPhase::Connecting,
                            Some(runtime.profile_name.clone()),
                            runtime.proxy_name.clone(),
                            Some(runtime.pid),
                            Some(runtime.started_at_unix_ms),
                            None,
                        );
                    }
                }
            }
            Ok(ManagerCommand::ProcessExited(sid, result)) => {
                if session.as_ref().map(|s| s.session_id) != Some(sid) {
                    continue;
                }
                let is_proxy_tun = session
                    .as_ref()
                    .map(|s| matches!(s.backend, SessionBackend::ProxyTun { .. }))
                    .unwrap_or(false);
                let label = if is_proxy_tun {
                    "Modo Solo Proxy"
                } else {
                    "OpenVPN"
                };
                let profile_name = session.as_ref().map(|s| s.profile_name.clone());
                let proxy_name = session.as_ref().and_then(|s| s.proxy_name.clone());
                session = None;

                match result {
                    Ok(()) => {
                        shared
                            .append_log(LogStream::Internal, format!("{label} terminó correctamente"));
                        shared.set_phase(VpnPhase::Idle, None, None, None, None, None);
                    }
                    Err(err) => {
                        let msg = format!("{label} terminó con error: {err:#}");
                        shared.append_log(LogStream::Internal, msg.clone());
                        shared.set_phase(
                            VpnPhase::Failed,
                            profile_name,
                            proxy_name,
                            None,
                            None,
                            Some(msg),
                        );
                    }
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn collect_helper_health_report() -> HelperHealthReport {
    let socket_path = Path::new(DEFAULT_SOCKET_PATH);
    let socket_exists = socket_path.exists();
    let socket_metadata = fs::metadata(socket_path).ok();
    let socket_is_unix = socket_metadata
        .as_ref()
        .map(|metadata| metadata.file_type().is_socket())
        .unwrap_or(false);
    let socket_mode = socket_metadata
        .as_ref()
        .map(|metadata| format!("{:04o}", metadata.permissions().mode() & 0o7777));
    let socket_uid = socket_metadata.as_ref().map(|metadata| metadata.uid());
    let socket_gid = socket_metadata.as_ref().map(|metadata| metadata.gid());

    let socket_accessible = UnixStream::connect(DEFAULT_SOCKET_PATH).is_ok();

    let socket_summary = if socket_exists && socket_is_unix {
        "El socket del helper existe y tiene formato Unix.".to_string()
    } else if socket_exists {
        "La ruta del helper existe, pero no es un socket Unix.".to_string()
    } else {
        "No existe el socket esperado del helper.".to_string()
    };

    let socket_details = Some(match (socket_mode, socket_uid, socket_gid) {
        (Some(mode), Some(uid), Some(gid)) => {
            format!(
                "ruta={}; modo={}; uid={}; gid={}",
                DEFAULT_SOCKET_PATH, mode, uid, gid
            )
        }
        _ => format!("ruta={}; sin metadatos disponibles", DEFAULT_SOCKET_PATH),
    });

    let socket_status = if socket_exists && socket_is_unix {
        HealthStatus::Ok
    } else {
        HealthStatus::Error
    };

    let access_status = if socket_accessible {
        HealthStatus::Ok
    } else if socket_exists {
        HealthStatus::Warn
    } else {
        HealthStatus::Error
    };

    let access_summary = if socket_accessible {
        "El helper puede aceptar conexiones en el socket IPC.".to_string()
    } else if socket_exists {
        "El socket existe, pero esta comprobación no pudo abrir una conexión local.".to_string()
    } else {
        "No se puede abrir el socket porque no está presente.".to_string()
    };

    let openvpn_check = Command::new("openvpn").arg("--version").output();
    let (openvpn_status, openvpn_summary, openvpn_details) = match openvpn_check {
        Ok(output) if output.status.success() => {
            let first_line = String::from_utf8_lossy(&output.stdout)
                .lines()
                .next()
                .unwrap_or("Versión de OpenVPN detectada")
                .to_string();

            (
                HealthStatus::Ok,
                "OpenVPN está instalado y responde correctamente.".to_string(),
                Some(first_line),
            )
        }
        Ok(output) => (
            HealthStatus::Warn,
            "OpenVPN existe, pero devolvió un estado no exitoso.".to_string(),
            Some(format!("exit_status={}", output.status)),
        ),
        Err(err) => (
            HealthStatus::Error,
            "OpenVPN no está disponible o no puede ejecutarse.".to_string(),
            Some(err.to_string()),
        ),
    };

    let update_resolv_conf_path = "/etc/openvpn/update-resolv-conf";
    let update_resolv_conf_exists = Path::new(update_resolv_conf_path).exists();
    let update_resolv_conf_status = if update_resolv_conf_exists {
        HealthStatus::Ok
    } else {
        HealthStatus::Warn
    };
    let update_resolv_conf_summary = if update_resolv_conf_exists {
        "Se encontró el script update-resolv-conf.".to_string()
    } else {
        "No se encontró update-resolv-conf; algunos perfiles pueden no actualizar DNS.".to_string()
    };

    let socket_unit = "vpn-desktopd.socket";
    let service_unit = "vpn-desktopd.service";

    let socket_unit_active = systemd_unit_is_active(socket_unit);
    let service_unit_active = systemd_unit_is_active(service_unit);
    let socket_unit_enabled = systemd_unit_is_enabled(socket_unit);
    let service_unit_enabled = systemd_unit_is_enabled(service_unit);

    let systemd_summary = format!(
        "socket_active={:?}; socket_enabled={:?}; service_active={:?}; service_enabled={:?}",
        socket_unit_active, socket_unit_enabled, service_unit_active, service_unit_enabled
    );

    let systemd_status = if socket_unit_active == Some(true) || socket_unit_enabled == Some(true) {
        HealthStatus::Ok
    } else {
        HealthStatus::Warn
    };

    let helper_binary_path = std::env::current_exe()
        .ok()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "desconocida".to_string());

    let items = vec![
        HelperHealthItem {
            key: "socket".to_string(),
            status: socket_status,
            summary: socket_summary,
            details: socket_details,
        },
        HelperHealthItem {
            key: "socket_access".to_string(),
            status: access_status,
            summary: access_summary,
            details: Some(format!("ruta={}", DEFAULT_SOCKET_PATH)),
        },
        HelperHealthItem {
            key: "openvpn".to_string(),
            status: openvpn_status,
            summary: openvpn_summary,
            details: openvpn_details,
        },
        HelperHealthItem {
            key: "update_resolv_conf".to_string(),
            status: update_resolv_conf_status,
            summary: update_resolv_conf_summary,
            details: Some(update_resolv_conf_path.to_string()),
        },
        HelperHealthItem {
            key: "systemd".to_string(),
            status: systemd_status,
            summary: "Estado observado de las units de systemd del helper.".to_string(),
            details: Some(systemd_summary),
        },
        HelperHealthItem {
            key: "tun_device".to_string(),
            status: if Path::new("/dev/net/tun").exists() {
                HealthStatus::Ok
            } else {
                HealthStatus::Warn
            },
            summary: if Path::new("/dev/net/tun").exists() {
                "Dispositivo /dev/net/tun disponible para VPN y modo Solo Proxy.".to_string()
            } else {
                "No se encontró /dev/net/tun.".to_string()
            },
            details: Some("/dev/net/tun".to_string()),
        },
        HelperHealthItem {
            key: "helper_binary".to_string(),
            status: HealthStatus::Ok,
            summary: "Ruta del binario actual del helper.".to_string(),
            details: Some(helper_binary_path),
        },
    ];

    HelperHealthReport {
        generated_at_unix_ms: crate::ipc::unix_time_ms_now(),
        items,
    }
}

fn systemd_unit_is_active(unit: &str) -> Option<bool> {
    Command::new("systemctl")
        .arg("is-active")
        .arg(unit)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()
        .map(|status| status.success())
}

fn systemd_unit_is_enabled(unit: &str) -> Option<bool> {
    Command::new("systemctl")
        .arg("is-enabled")
        .arg(unit)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()
        .map(|status| status.success())
}

fn spawn_proxy_only_session(
    session_id: u64,
    request: &ConnectRequest,
    proxy: crate::ipc::ProxyRuntime,
    shared: Arc<SharedState>,
    manager_tx: Sender<ManagerCommand>,
) -> Result<SessionRuntime> {
    let proxy_name = Some(proxy.name.clone());
    let profile_name = request.profile_name.clone();
    let started_at_unix_ms = crate::ipc::unix_time_ms_now();
    let pid = std::process::id();

    let log_shared = Arc::clone(&shared);
    let log_cb: crate::proxy_tun::LogCallback = Arc::new(move |stream, line| {
        log_shared.append_log(stream, line);
    });

    let connected_tx = manager_tx.clone();
    let on_connected: crate::proxy_tun::ConnectedCallback = Box::new(move || {
        let _ = connected_tx.send(ManagerCommand::ProcessConnected(session_id));
    });

    let exit_tx = manager_tx;
    let on_exit: crate::proxy_tun::ExitCallback = Box::new(move |result| {
        let _ = exit_tx.send(ManagerCommand::ProcessExited(session_id, result));
    });

    let handle = crate::proxy_tun::spawn_proxy_tun(
        proxy,
        request.bypass_hosts.clone(),
        log_cb,
        on_connected,
        on_exit,
    )?;

    Ok(SessionRuntime {
        session_id,
        backend: SessionBackend::ProxyTun { handle },
        profile_name,
        proxy_name,
        pid,
        started_at_unix_ms,
    })
}

fn spawn_openvpn(
    session_id: u64,
    request: &ConnectRequest,
    shared: Arc<SharedState>,
    manager_tx: Sender<ManagerCommand>,
) -> Result<SessionRuntime> {
    let runtime_dir = TempDir::new().context("no se pudo crear directorio temporal")?;

    let mut vpn_auth_file = NamedTempFile::new_in(runtime_dir.path())
        .context("no se pudo crear fichero temporal de auth VPN")?;
    writeln!(vpn_auth_file, "{}", request.username)?;
    writeln!(vpn_auth_file, "{}", request.password)?;

    let mut proxy_auth_file = None;
    let mut args = vec![
        "--config".to_string(),
        request.config_path.display().to_string(),
        "--auth-user-pass".to_string(),
        vpn_auth_file.path().display().to_string(),
        "--keepalive".to_string(),
        "10".to_string(),
        "30".to_string(),
        "--ping-timer-rem".to_string(),
        "--resolv-retry".to_string(),
        "infinite".to_string(),
        "--connect-retry".to_string(),
        "2".to_string(),
        "15".to_string(),
        "--verb".to_string(),
        "3".to_string(),
    ];

    if let Some(proxy) = &request.proxy {
        args.push("--http-proxy".into());
        args.push(proxy.host.clone());
        args.push(proxy.port.to_string());

        if let Some(method) = proxy.auth_method.as_openvpn_arg() {
            let mut file = NamedTempFile::new_in(runtime_dir.path())
                .context("no se pudo crear fichero temporal de auth proxy")?;
            writeln!(file, "{}", proxy.username)?;
            writeln!(file, "{}", proxy.password)?;
            args.push(file.path().display().to_string());
            args.push(method.to_string());
            proxy_auth_file = Some(file);
        }
    }

    if request.use_update_resolv_conf {
        args.push("--script-security".into());
        args.push("2".into());
        args.push("--up".into());
        args.push("/etc/openvpn/update-resolv-conf".into());
        args.push("--down".into());
        args.push("/etc/openvpn/update-resolv-conf".into());
        args.push("--down-pre".into());
    }

    for host in &request.bypass_hosts {
        let trimmed = host.trim();
        if !trimmed.is_empty() {
            args.push("--route".into());
            args.push(trimmed.to_string());
            args.push("255.255.255.255".into());
            args.push("net_gateway".into());
        }
    }

    shared.append_log(LogStream::Internal, format!("$ openvpn {}", args.join(" ")));

    let mut child = Command::new("openvpn")
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("falló spawn de openvpn")?;

    let pid = child.id();
    let profile_name = request.profile_name.clone();
    let proxy_name = request.proxy.as_ref().map(|p| p.name.clone());
    let started_at_unix_ms = crate::ipc::unix_time_ms_now();

    if let Some(stdout) = child.stdout.take() {
        let shared = Arc::clone(&shared);
        let manager_tx = manager_tx.clone();
        thread::Builder::new()
            .name("vpn-desktopd-openvpn-stdout".into())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().flatten() {
                    if line.contains("Initialization Sequence Completed") {
                        let _ = manager_tx.send(ManagerCommand::ProcessConnected(session_id));
                    } else if is_reconnecting_line(&line) {
                        let _ = manager_tx.send(ManagerCommand::ProcessReconnecting(
                            session_id,
                            extract_reconnecting_reason(&line),
                        ));
                    }
                    shared.append_log(LogStream::Stdout, line);
                }
            })
            .ok();
    }

    if let Some(stderr) = child.stderr.take() {
        let shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("vpn-desktopd-openvpn-stderr".into())
            .spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().flatten() {
                    shared.append_log(LogStream::Stderr, line);
                }
            })
            .ok();
    }

    Ok(SessionRuntime {
        session_id,
        backend: SessionBackend::OpenVpn {
            child,
            _runtime_dir: runtime_dir,
            _vpn_auth_file: vpn_auth_file,
            _proxy_auth_file: proxy_auth_file,
        },
        profile_name,
        proxy_name,
        pid,
        started_at_unix_ms,
    })
}

fn stop_openvpn(child: &mut Child, pid: u32, shared: Arc<SharedState>) -> Result<()> {
    let term_status = Command::new("/bin/kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status();

    match term_status {
        Ok(status) if status.success() => {
            shared.append_log(
                LogStream::Internal,
                format!("SIGTERM enviado a openvpn pid {pid}"),
            );
        }
        Ok(status) => {
            shared.append_log(
                LogStream::Internal,
                format!("kill -TERM devolvió estado no exitoso: {status}"),
            );
        }
        Err(err) => {
            shared.append_log(
                LogStream::Internal,
                format!("no se pudo ejecutar kill -TERM: {err}"),
            );
        }
    }

    for _ in 0..20 {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => thread::sleep(Duration::from_millis(250)),
            Err(err) => return Err(anyhow!("try_wait falló: {err}")),
        }
    }

    shared.append_log(
        LogStream::Internal,
        "OpenVPN no salió tras SIGTERM; forzando kill()",
    );
    child.kill().context("kill() falló")?;
    child.wait().context("wait() tras kill falló")?;
    Ok(())
}

fn is_reconnecting_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("inactivity timeout (--ping-restart)")
        || lower.contains("process restarting")
        || lower.contains("connection reset, restarting")
        || lower.contains("restart pause,")
        || lower.contains("tls error: tls key negotiation failed")
        || lower.contains("tls error: local/remote tls keys are out of sync")
        || (lower.contains("sigusr1") && lower.contains("restarting"))
}

fn extract_reconnecting_reason(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    if lower.contains("ping-restart") || lower.contains("inactivity timeout") {
        "inactividad / ping agotado".to_string()
    } else if lower.contains("connection reset") {
        "conexión reiniciada por el servidor/proxy".to_string()
    } else if lower.contains("tls error") {
        "error de negociación TLS / red inestable".to_string()
    } else if lower.contains("sigusr1") {
        "señal de reinicio recibida".to_string()
    } else {
        "reinicio de conexión".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_reconnecting_line() {
        assert!(is_reconnecting_line("[server] Inactivity timeout (--ping-restart), restarting"));
        assert!(is_reconnecting_line("SIGUSR1[soft,ping-restart] received, process restarting"));
        assert!(is_reconnecting_line("Connection reset, restarting [-1]"));
        assert!(is_reconnecting_line("Restart pause, 5 second(s)"));
        assert!(is_reconnecting_line("TLS Error: TLS key negotiation failed to occur within 60 seconds (check your network connectivity)"));
        assert!(is_reconnecting_line("TLS Error: local/remote TLS keys are out of sync: [AF_INET]1.2.3.4:1194"));
        assert!(!is_reconnecting_line("Initialization Sequence Completed"));
        assert!(!is_reconnecting_line("Peer Connection Initiated with [AF_INET]1.2.3.4:1194"));
    }

    #[test]
    fn test_extract_reconnecting_reason() {
        assert_eq!(
            extract_reconnecting_reason("[server] Inactivity timeout (--ping-restart), restarting"),
            "inactividad / ping agotado"
        );
        assert_eq!(
            extract_reconnecting_reason("Connection reset, restarting [-1]"),
            "conexión reiniciada por el servidor/proxy"
        );
        assert_eq!(
            extract_reconnecting_reason("TLS Error: TLS key negotiation failed"),
            "error de negociación TLS / red inestable"
        );
    }
}


