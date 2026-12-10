use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::prelude::{Engine as _, BASE64_STANDARD};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tun2proxy::{ArgDns, Args as Tun2ProxyArgs, ProxyParameters};

use crate::ipc::{LogStream, ProxyAuthMethod, ProxyRuntime};

pub const TUN_DEVICE_NAME: &str = "vpnd-tun0";
const TUN_LOCAL_IP: Ipv4Addr = Ipv4Addr::new(198, 19, 254, 2);
const TUN_PEER_IP: Ipv4Addr = Ipv4Addr::new(198, 19, 254, 1);
const TUN_NETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 252);
const VIRTUAL_DNS_POOL_CIDR: &str = "198.18.0.0/16";
const TUN_MTU: u16 = 1500;
const RESOLV_BACKUP_PATH: &str = "/run/vpn-desktop/resolv.conf.proxy-backup";

const PRIVATE_BYPASS_CIDRS: &[&str] = &[
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
];

pub type LogCallback = Arc<dyn Fn(LogStream, String) + Send + Sync>;
pub type ExitCallback = Box<dyn FnOnce(Result<()>) + Send + 'static>;
pub type ConnectedCallback = Box<dyn FnOnce() + Send + 'static>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalRoute {
    pub gateway: Option<Ipv4Addr>,
    pub iface: String,
    pub metric: u32,
}

pub struct ProxyTunHandle {
    shutdown: CancellationToken,
    network_guard: Arc<Mutex<NetworkStateGuard>>,
    join_handle: Option<JoinHandle<()>>,
}

impl ProxyTunHandle {
    pub fn stop(&mut self, log: &LogCallback) {
        self.shutdown.cancel();

        if let Ok(mut guard) = self.network_guard.lock() {
            guard.teardown(Some(log));
        }

        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ProxyTunHandle {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Ok(mut guard) = self.network_guard.lock() {
            guard.teardown(None);
        }
    }
}

/// Limpia cualquier estado residual si el daemon anterior murió abruptamente (ej. corte eléctrico o SIGKILL).
pub fn cleanup_stale_network_state() {
    let _ = Command::new("iptables")
        .args([
            "-w",
            "2",
            "-D",
            "OUTPUT",
            "-o",
            TUN_DEVICE_NAME,
            "-p",
            "udp",
            "--dport",
            "443",
            "-j",
            "REJECT",
            "--reject-with",
            "icmp-port-unreachable",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let _ = Command::new("ip")
        .args(["link", "del", TUN_DEVICE_NAME])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    if Path::new(RESOLV_BACKUP_PATH).exists() {
        if let Ok(backup) = fs::read(RESOLV_BACKUP_PATH) {
            let _ = fs::write("/etc/resolv.conf", backup);
        }
        let _ = fs::remove_file(RESOLV_BACKUP_PATH);
    }
}

#[derive(Default)]
struct NetworkStateGuard {
    tun_name: String,
    added_tun_routes: Vec<String>,
    added_bypass_routes: Vec<(String, PhysicalRoute)>,
    quic_reject_installed: bool,
    used_resolvectl: bool,
    wrote_resolv_backup: bool,
    torn_down: bool,
}

impl NetworkStateGuard {
    fn new(tun_name: impl Into<String>) -> Self {
        let mut guard = Self::default();
        guard.tun_name = tun_name.into();
        guard
    }

    fn teardown(&mut self, log: Option<&LogCallback>) {
        if self.torn_down {
            return;
        }
        self.torn_down = true;

        let emit = |msg: String| {
            if let Some(cb) = log {
                cb(LogStream::Internal, msg);
            }
        };

        if self.quic_reject_installed {
            let _ = Command::new("iptables")
                .args([
                    "-w",
                    "2",
                    "-D",
                    "OUTPUT",
                    "-o",
                    &self.tun_name,
                    "-p",
                    "udp",
                    "--dport",
                    "443",
                    "-j",
                    "REJECT",
                    "--reject-with",
                    "icmp-port-unreachable",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            self.quic_reject_installed = false;
        }

        if self.used_resolvectl {
            let _ = Command::new("resolvectl")
                .args(["revert", &self.tun_name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = Command::new("resolvectl")
                .arg("flush-caches")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            self.used_resolvectl = false;
        }

        if self.wrote_resolv_backup {
            if let Ok(backup) = fs::read(RESOLV_BACKUP_PATH) {
                let _ = fs::write("/etc/resolv.conf", backup);
            }
            let _ = fs::remove_file(RESOLV_BACKUP_PATH);
            self.wrote_resolv_backup = false;
        }

        for cidr in self.added_tun_routes.drain(..) {
            let _ = Command::new("ip")
                .args(["-4", "route", "del", &cidr, "dev", &self.tun_name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }

        for (cidr, phys) in self.added_bypass_routes.drain(..) {
            let mut cmd = Command::new("ip");
            cmd.args(["-4", "route", "del", &cidr]);
            if let Some(gw) = phys.gateway {
                cmd.args(["via", &gw.to_string()]);
            }
            cmd.args(["dev", &phys.iface]);
            let _ = cmd.stdout(Stdio::null()).stderr(Stdio::null()).status();
        }

        if !self.tun_name.is_empty() {
            let _ = Command::new("ip")
                .args(["link", "del", &self.tun_name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }

        emit("Red y DNS restaurados tras detener modo Solo Proxy.".to_string());
    }
}

impl Drop for NetworkStateGuard {
    fn drop(&mut self) {
        self.teardown(None);
    }
}

pub fn spawn_proxy_tun(
    proxy: ProxyRuntime,
    bypass_hosts: Vec<String>,
    log: LogCallback,
    on_connected: ConnectedCallback,
    on_exit: ExitCallback,
) -> Result<ProxyTunHandle> {
    if !Path::new("/dev/net/tun").exists() {
        bail!("No existe /dev/net/tun en el sistema; el kernel no tiene soporte TUN disponible.");
    }

    cleanup_stale_network_state();

    let phys_route = detect_physical_default_route()
        .context("No se encontró una ruta por defecto física activa (Wi-Fi o Ethernet)")?;

    log(
        LogStream::Internal,
        format!(
            "Interfaz física detectada: '{}' (gateway: {})",
            phys_route.iface,
            phys_route
                .gateway
                .map(|g| g.to_string())
                .unwrap_or_else(|| "enlace directo".into())
        ),
    );

    let proxy_ips = resolve_host_ipv4s(&proxy.host).with_context(|| {
        format!(
            "No se pudo resolver la dirección del proxy '{}'",
            proxy.host
        )
    })?;
    if proxy_ips.is_empty() {
        bail!(
            "El servidor proxy '{}' no devolvió ninguna dirección IPv4.",
            proxy.host
        );
    }

    let primary_proxy_addr = SocketAddr::V4(SocketAddrV4::new(proxy_ips[0], proxy.port));
    log(
        LogStream::Internal,
        format!(
            "Proxy HTTP resuelto: {}:{} -> {} (auth: {:?})",
            proxy.host, proxy.port, primary_proxy_addr, proxy.auth_method
        ),
    );

    let mut extra_bypass_cidrs = Vec::new();
    for entry in &bypass_hosts {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains('/') {
            extra_bypass_cidrs.push(trimmed.to_string());
        } else if let Ok(ip) = trimmed.parse::<Ipv4Addr>() {
            extra_bypass_cidrs.push(format!("{ip}/32"));
        } else {
            match resolve_host_ipv4s(trimmed) {
                Ok(ips) => {
                    for ip in ips {
                        extra_bypass_cidrs.push(format!("{ip}/32"));
                    }
                }
                Err(err) => {
                    log(
                        LogStream::Internal,
                        format!(
                            "Aviso: no se pudo resolver host excluido '{}': {}",
                            trimmed, err
                        ),
                    );
                }
            }
        }
    }

    let shutdown = CancellationToken::new();
    let network_guard = Arc::new(Mutex::new(NetworkStateGuard::new(TUN_DEVICE_NAME)));

    let thread_shutdown = shutdown.clone();
    let thread_guard = Arc::clone(&network_guard);
    let thread_log = Arc::clone(&log);

    let join_handle = thread::Builder::new()
        .name("vpn-desktopd-proxy-tun".into())
        .spawn(move || {
            let result = run_proxy_tun_blocking(
                proxy,
                proxy_ips,
                phys_route,
                extra_bypass_cidrs,
                thread_shutdown,
                thread_guard,
                thread_log,
                on_connected,
            );
            on_exit(result);
        })
        .context("No se pudo iniciar el hilo del motor Solo Proxy")?;

    Ok(ProxyTunHandle {
        shutdown,
        network_guard,
        join_handle: Some(join_handle),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_proxy_tun_blocking(
    proxy: ProxyRuntime,
    proxy_ips: Vec<Ipv4Addr>,
    phys_route: PhysicalRoute,
    extra_bypass_cidrs: Vec<String>,
    shutdown: CancellationToken,
    network_guard: Arc<Mutex<NetworkStateGuard>>,
    log: LogCallback,
    on_connected: ConnectedCallback,
) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("No se pudo inicializar el runtime asíncrono Tokio")?;

    rt.block_on(async move {
        let proxy_addrs: Vec<SocketAddr> = proxy_ips
            .iter()
            .map(|ip| SocketAddr::V4(SocketAddrV4::new(*ip, proxy.port)))
            .collect();

        let shared_bridge = Arc::new(UpstreamBridgeConfig {
            proxy: proxy.clone(),
            proxy_addrs,
            bind_iface: Some(phys_route.iface.clone()),
            workstation: detect_workstation_name(),
            port_80_relay_mode: AtomicBool::new(false),
            ever_authenticated: AtomicBool::new(false),
            fatal_auth_error_reported: AtomicBool::new(false),
            log: Arc::clone(&log),
            shutdown: shutdown.clone(),
            fatal_error: Mutex::new(None),
        });

        // 1. Verificación previa de alcance TCP y credenciales antes de tocar rutas/DNS.
        log(
            LogStream::Internal,
            format!(
                "Verificando conectividad y autenticación con el proxy {}:{}...",
                proxy.host, proxy.port
            ),
        );
        verify_upstream_preflight(&shared_bridge).await?;
        log(
            LogStream::Internal,
            "Proxy alcanzable y credenciales aceptadas.".to_string(),
        );

        // 2. Arrancar el adaptador HTTP local en loopback (127.0.0.1:0).
        let local_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("No se pudo abrir el puerto local del adaptador HTTP")?;
        let local_bridge_addr = local_listener.local_addr()?;

        let bridge_cfg = Arc::clone(&shared_bridge);
        let bridge_shutdown = shutdown.clone();
        let bridge_task = tokio::spawn(async move {
            run_local_http_bridge(local_listener, bridge_cfg, bridge_shutdown).await;
        });

        // 3. Crear la interfaz TUN virtual `vpnd-tun0`.
        let mut tun_config = tun::Configuration::default();
        tun_config
            .tun_name(TUN_DEVICE_NAME)
            .address(TUN_LOCAL_IP)
            .destination(TUN_PEER_IP)
            .netmask(TUN_NETMASK)
            .mtu(TUN_MTU)
            .up();

        #[cfg(target_os = "linux")]
        tun_config.platform_config(|cfg| {
            #[allow(deprecated)]
            cfg.packet_information(false);
            cfg.ensure_root_privileges(true);
        });

        let tun_device = tun::create_as_async(&tun_config)
            .context("No se pudo crear la interfaz virtual TUN (verifica permisos CAP_NET_ADMIN)")?;

        // 4. Configurar rutas divididas, bypass de LAN/proxy y DNS virtual con resolvectl.
        {
            let mut guard = network_guard
                .lock()
                .map_err(|_| anyhow!("Mutex de estado de red envenenado"))?;
            configure_linux_routes_and_dns(
                &mut guard,
                &phys_route,
                &proxy_ips,
                &extra_bypass_cidrs,
                &log,
            )?;
        }

        // 5. Preparar argumentos de tun2proxy en modo Virtual DNS (FakeIP).
        let local_proxy_url = format!("http://{local_bridge_addr}");
        let proxy_params = ProxyParameters::try_from(local_proxy_url.as_str())
            .map_err(|e| anyhow!("URL interna de proxy inválida: {e}"))?;

        let mut t2p_args = Tun2ProxyArgs::default();
        t2p_args
            .proxy(proxy_params)
            .tun(TUN_DEVICE_NAME.to_string())
            .dns(ArgDns::Virtual)
            .dns_addr(IpAddr::V4(TUN_PEER_IP))
            .setup(false)
            .ipv6_enabled(false);
        t2p_args.mtu = TUN_MTU;
        t2p_args.tcp_mss = Some(TUN_MTU - 40);
        t2p_args.max_sessions = 512;
        if let Ok(pool) = VIRTUAL_DNS_POOL_CIDR.parse() {
            t2p_args.virtual_dns_pool = pool;
        }

        log(
            LogStream::Stdout,
            format!(
                "Initialization Sequence Completed (Modo Solo Proxy activo en {} -> {}:{})",
                TUN_DEVICE_NAME, proxy.host, proxy.port
            ),
        );
        on_connected();

        // 6. Ejecutar bucle principal de paquetes TUN -> pila TCP/IP -> adaptador HTTP.
        let run_res = tun2proxy::run(tun_device, TUN_MTU, t2p_args, shutdown.clone()).await;

        shutdown.cancel();
        bridge_task.abort();
        let _ = bridge_task.await;

        if let Ok(mut guard) = network_guard.lock() {
            guard.teardown(Some(&log));
        }

        if let Ok(mut fatal_lock) = shared_bridge.fatal_error.lock() {
            if let Some(fatal_msg) = fatal_lock.take() {
                return Err(anyhow!(fatal_msg));
            }
        }

        run_res
            .map(|_| ())
            .map_err(|e| anyhow!("El motor TUN finalizó con error: {e}"))
    })
}

fn configure_linux_routes_and_dns(
    guard: &mut NetworkStateGuard,
    phys_route: &PhysicalRoute,
    proxy_ips: &[Ipv4Addr],
    extra_bypass_cidrs: &[String],
    log: &LogCallback,
) -> Result<()> {
    run_ip_cmd(&["link", "set", "dev", TUN_DEVICE_NAME, "up"])
        .context("No se pudo activar la interfaz TUN")?;

    // Bypass obligatorio hacia las IPs reales del proxy HTTP para evitar bucles de ruta.
    let mut seen_bypass = HashSet::new();
    for ip in proxy_ips {
        let cidr = format!("{ip}/32");
        if seen_bypass.insert(cidr.clone()) && try_add_bypass_route(&cidr, phys_route) {
            guard.added_bypass_routes.push((cidr, phys_route.clone()));
        }
    }

    // Bypass de redes privadas/intranet (10/8, 172.16/12, 192.168/16, 100.64/10) y hosts excluidos.
    for cidr in PRIVATE_BYPASS_CIDRS
        .iter()
        .copied()
        .map(str::to_string)
        .chain(extra_bypass_cidrs.iter().cloned())
    {
        if seen_bypass.insert(cidr.clone()) && try_add_bypass_route(&cidr, phys_route) {
            guard.added_bypass_routes.push((cidr, phys_route.clone()));
        }
    }

    // Rutas divididas (def1) hacia vpnd-tun0 sin borrar la ruta default original.
    let peer_str = TUN_PEER_IP.to_string();
    for cidr in ["0.0.0.0/1", "128.0.0.0/1", VIRTUAL_DNS_POOL_CIDR] {
        run_ip_cmd(&[
            "-4",
            "route",
            "replace",
            cidr,
            "via",
            &peer_str,
            "dev",
            TUN_DEVICE_NAME,
        ])
        .with_context(|| format!("No se pudo instalar la ruta {cidr} en {TUN_DEVICE_NAME}"))?;
        guard.added_tun_routes.push(cidr.to_string());
    }

    // Rechazo rápido de QUIC (UDP:443) para que Chrome/Firefox pasen a HTTPS TCP:443 sin espera.
    if Command::new("iptables")
        .args([
            "-w",
            "2",
            "-I",
            "OUTPUT",
            "-o",
            TUN_DEVICE_NAME,
            "-p",
            "udp",
            "--dport",
            "443",
            "-j",
            "REJECT",
            "--reject-with",
            "icmp-port-unreachable",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        guard.quic_reject_installed = true;
    }

    // Configurar DNS virtual (FakeIP) mediante systemd-resolved (resolvectl) o fallback.
    if is_systemd_resolved_active() {
        let dns_ok = Command::new("resolvectl")
            .args(["dns", TUN_DEVICE_NAME, &peer_str])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let domain_ok = Command::new("resolvectl")
            .args(["domain", TUN_DEVICE_NAME, "~."])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let _ = Command::new("resolvectl")
            .args(["default-route", TUN_DEVICE_NAME, "yes"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("resolvectl")
            .args(["dnssec", TUN_DEVICE_NAME, "no"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("resolvectl")
            .args(["dnsovertls", TUN_DEVICE_NAME, "no"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("resolvectl")
            .arg("flush-caches")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        if dns_ok && domain_ok {
            guard.used_resolvectl = true;
            log(
                LogStream::Internal,
                format!(
                    "DNS virtual configurado en systemd-resolved ({} -> {}, pool FakeIP {})",
                    TUN_DEVICE_NAME, peer_str, VIRTUAL_DNS_POOL_CIDR
                ),
            );
        } else {
            bail!("Falló la configuración de DNS en systemd-resolved mediante resolvectl.");
        }
    } else {
        if let Some(parent) = Path::new(RESOLV_BACKUP_PATH).parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(existing) = fs::read("/etc/resolv.conf") {
            fs::write(RESOLV_BACKUP_PATH, existing)
                .context("No se pudo respaldar /etc/resolv.conf")?;
            fs::write("/etc/resolv.conf", format!("nameserver {peer_str}\n")).context(
                "No se pudo actualizar /etc/resolv.conf (systemd-resolved no está activo)",
            )?;
            guard.wrote_resolv_backup = true;
            log(
                LogStream::Internal,
                format!("DNS virtual escrito en /etc/resolv.conf ({peer_str})"),
            );
        }
    }

    Ok(())
}

fn try_add_bypass_route(cidr: &str, phys: &PhysicalRoute) -> bool {
    let mut cmd = Command::new("ip");
    cmd.args(["-4", "route", "add", cidr]);
    if let Some(gw) = phys.gateway {
        cmd.args(["via", &gw.to_string()]);
    }
    cmd.args(["dev", &phys.iface]);
    cmd.stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn run_ip_cmd(args: &[&str]) -> Result<()> {
    let output = Command::new("ip")
        .args(args)
        .output()
        .with_context(|| format!("No se pudo ejecutar 'ip {}'", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("'ip {}' falló: {}", args.join(" "), stderr.trim());
    }
    Ok(())
}

fn is_systemd_resolved_active() -> bool {
    Command::new("systemctl")
        .args(["is-active", "--quiet", "systemd-resolved"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn detect_physical_default_route() -> Result<PhysicalRoute> {
    let output = Command::new("ip")
        .args(["-4", "route", "show", "table", "main", "default"])
        .output()
        .context("No se pudo consultar 'ip -4 route show default'")?;
    if !output.status.success() {
        bail!("'ip -4 route show default' devolvió estado de error");
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_physical_default_route(&text)
        .ok_or_else(|| anyhow!("No hay ninguna ruta por defecto física activa"))
}

pub fn parse_physical_default_route(output: &str) -> Option<PhysicalRoute> {
    let mut candidates = Vec::new();

    for line in output.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.first().copied() != Some("default") {
            continue;
        }

        let mut gateway: Option<Ipv4Addr> = None;
        let mut iface: Option<String> = None;
        let mut metric: u32 = 0;

        let mut idx = 1;
        while idx < tokens.len() {
            match tokens[idx] {
                "via" if idx + 1 < tokens.len() => {
                    gateway = tokens[idx + 1].parse::<Ipv4Addr>().ok();
                    idx += 2;
                }
                "dev" if idx + 1 < tokens.len() => {
                    iface = Some(tokens[idx + 1].to_string());
                    idx += 2;
                }
                "metric" if idx + 1 < tokens.len() => {
                    metric = tokens[idx + 1].parse::<u32>().unwrap_or(0);
                    idx += 2;
                }
                _ => idx += 1,
            }
        }

        if let Some(dev) = iface {
            if dev.starts_with("vpnd-tun")
                || dev.starts_with("tun")
                || dev.starts_with("tap")
                || dev == "lo"
            {
                continue;
            }
            candidates.push(PhysicalRoute {
                gateway,
                iface: dev,
                metric,
            });
        }
    }

    candidates.sort_by_key(|c| c.metric);
    candidates.into_iter().next()
}

fn resolve_host_ipv4s(host: &str) -> Result<Vec<Ipv4Addr>> {
    let trimmed = host.trim();
    if let Ok(ip) = trimmed.parse::<Ipv4Addr>() {
        return Ok(vec![ip]);
    }

    let addrs = (trimmed, 80u16)
        .to_socket_addrs()
        .with_context(|| format!("Fallo DNS resolviendo '{trimmed}'"))?;

    let mut ipv4s = Vec::new();
    for addr in addrs {
        if let SocketAddr::V4(v4) = addr {
            if !ipv4s.contains(v4.ip()) {
                ipv4s.push(*v4.ip());
            }
        }
    }
    Ok(ipv4s)
}

fn detect_workstation_name() -> String {
    if let Ok(raw) = fs::read_to_string("/etc/hostname") {
        let cleaned: String = raw
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        if !cleaned.is_empty() {
            return cleaned.to_ascii_uppercase();
        }
    }
    "LINUX-PC".to_string()
}

// ─── Conector Local HTTP -> Proxy Corporativo (None / Basic / NTLMv2) ────────

struct UpstreamBridgeConfig {
    proxy: ProxyRuntime,
    proxy_addrs: Vec<SocketAddr>,
    bind_iface: Option<String>,
    workstation: String,
    port_80_relay_mode: AtomicBool,
    ever_authenticated: AtomicBool,
    fatal_auth_error_reported: AtomicBool,
    log: LogCallback,
    shutdown: CancellationToken,
    fatal_error: Mutex<Option<String>>,
}

impl UpstreamBridgeConfig {
    fn report_auth_failure(&self) {
        let msg = format!(
            "Autenticación fallida en el proxy '{}' (HTTP 407). Revisa tus credenciales ({:?}).",
            self.proxy.name, self.proxy.auth_method
        );
        (self.log)(LogStream::Stderr, msg.clone());

        if !self.ever_authenticated.load(Ordering::Relaxed)
            && !self.fatal_auth_error_reported.swap(true, Ordering::Relaxed)
        {
            if let Ok(mut guard) = self.fatal_error.lock() {
                *guard = Some(msg);
            }
            self.shutdown.cancel();
        }
    }
}

async fn verify_upstream_preflight(cfg: &UpstreamBridgeConfig) -> Result<()> {
    let mut stream = connect_to_upstream_proxy(&cfg.proxy_addrs, cfg.bind_iface.as_deref())
        .await
        .with_context(|| {
            format!(
                "No se pudo conectar por TCP al proxy {}:{}",
                cfg.proxy.host, cfg.proxy.port
            )
        })?;

    if matches!(cfg.proxy.auth_method, ProxyAuthMethod::None) {
        return Ok(());
    }

    // Validamos las credenciales enviando una petición autenticada inocua.
    // Si las credenciales son incorrectas, el proxy responde 407 tras recibir Basic o NTLM Type 3.
    // Cualquier código != 407 (200, 301, 403 por ACL, 502, etc.) confirma que las credenciales fueron aceptadas.
    let probe_target = "detectportal.firefox.com:443";
    let status = match cfg.proxy.auth_method {
        ProxyAuthMethod::None => 200,
        ProxyAuthMethod::Basic => {
            let auth_hdr = build_basic_auth_header(&cfg.proxy.username, &cfg.proxy.password);
            let req = format!(
                "CONNECT {probe_target} HTTP/1.1\r\nHost: {probe_target}\r\nProxy-Authorization: {auth_hdr}\r\nProxy-Connection: close\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await?;
            let (head, _) = timeout(Duration::from_secs(8), read_http_response_head(&mut stream))
                .await
                .context("Tiempo de espera agotado esperando respuesta del proxy")??;
            head.status
        }
        ProxyAuthMethod::Ntlm => {
            let (head, _) = timeout(
                Duration::from_secs(10),
                perform_ntlm_connect_handshake(
                    &mut stream,
                    probe_target,
                    &cfg.proxy.username,
                    &cfg.proxy.password,
                    &cfg.workstation,
                ),
            )
            .await
            .context("Tiempo de espera agotado durante negociación NTLMv2 con el proxy")??;
            head.status
        }
    };

    if status == 407 {
        bail!(
            "Autenticación fallida en el proxy '{}' (HTTP 407): revisa usuario, dominio o contraseña.",
            cfg.proxy.name
        );
    }

    cfg.ever_authenticated.store(true, Ordering::Relaxed);
    Ok(())
}

async fn run_local_http_bridge(
    listener: TcpListener,
    cfg: Arc<UpstreamBridgeConfig>,
    shutdown: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            accept_res = listener.accept() => {
                let Ok((client, _)) = accept_res else {
                    continue;
                };
                let _ = client.set_nodelay(true);
                let cfg_clone = Arc::clone(&cfg);
                tokio::spawn(async move {
                    let _ = handle_bridge_client(client, &cfg_clone).await;
                });
            }
        }
    }
}

async fn handle_bridge_client(mut client: TcpStream, cfg: &UpstreamBridgeConfig) -> Result<()> {
    let (req_head, mut client_preread) =
        timeout(Duration::from_secs(10), read_http_request_head(&mut client))
            .await
            .context("Timeout leyendo solicitud local de tun2proxy")??;

    if !req_head.method.eq_ignore_ascii_case("CONNECT") {
        client
            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    }

    let (mut target_host, target_port) = parse_host_port(&req_head.target, 443)?;
    let host_is_fake_ip = is_virtual_dns_host(&target_host);

    // Si es puerto 80 y ya sabemos que Squid prohíbe CONNECT :80 (o llegó una FakeIP cruda en :80),
    // pasamos directamente a modo relay HTTP estándar (GET http://host/ruta).
    if target_port == 80
        && (host_is_fake_ip || cfg.port_80_relay_mode.load(Ordering::Relaxed))
    {
        return handle_port_80_http_relay(
            &mut client,
            &mut client_preread,
            &target_host,
            host_is_fake_ip,
            cfg,
        )
        .await;
    }

    // Si llegó una FakeIP cruda (198.18.x.x) en un puerto TLS (ej. caché >60s en alguna app),
    // aceptamos el túnel local y extraemos el dominio real desde el TLS ClientHello SNI.
    let mut tls_initial_payload = Vec::new();
    if host_is_fake_ip {
        client
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .await?;
        tls_initial_payload.append(&mut client_preread);
        let mut tmp = [0u8; 4096];
        let n = timeout(Duration::from_secs(8), client.read(&mut tmp))
            .await
            .context("Timeout esperando TLS ClientHello para recuperar SNI")??;
        if n == 0 {
            return Ok(());
        }
        tls_initial_payload.extend_from_slice(&tmp[..n]);
        if let Some(sni) = extract_tls_sni(&tls_initial_payload) {
            target_host = sni;
        } else {
            bail!("Se recibió IP virtual {target_host}:{target_port} sin mapeo DNS ni SNI TLS");
        }
    }

    let authority = format_authority(&target_host, target_port);
    let mut upstream = connect_to_upstream_proxy(&cfg.proxy_addrs, cfg.bind_iface.as_deref()).await?;

    let (resp_head, upstream_preread) = establish_upstream_connect(
        &mut upstream,
        &authority,
        &cfg.proxy,
        &cfg.workstation,
    )
    .await?;

    if (200..300).contains(&resp_head.status) {
        cfg.ever_authenticated.store(true, Ordering::Relaxed);
        if !host_is_fake_ip {
            client
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await?;
        }
        if !client_preread.is_empty() {
            upstream.write_all(&client_preread).await?;
        }
        if !tls_initial_payload.is_empty() {
            upstream.write_all(&tls_initial_payload).await?;
        }
        if !upstream_preread.is_empty() {
            client.write_all(&upstream_preread).await?;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        return Ok(());
    }

    // Fallback automático si el proxy Squid rechaza CONNECT en puerto 80 (!SSL_ports -> 403/405/501)
    if target_port == 80 && !host_is_fake_ip && matches!(resp_head.status, 400 | 403 | 405 | 501) {
        drop(upstream);
        if !cfg.port_80_relay_mode.swap(true, Ordering::Relaxed) {
            (cfg.log)(
                LogStream::Internal,
                format!(
                    "El proxy rechazó CONNECT en puerto 80 (HTTP {}); activando relay HTTP directo para tráfico en puerto 80.",
                    resp_head.status
                ),
            );
        }
        return handle_port_80_http_relay(
            &mut client,
            &mut client_preread,
            &target_host,
            false,
            cfg,
        )
        .await;
    }

    if resp_head.status == 407 {
        cfg.report_auth_failure();
        if !host_is_fake_ip {
            let _ = client
                .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nConnection: close\r\n\r\n")
                .await;
        }
        return Ok(());
    }

    if !host_is_fake_ip {
        let status_line = format!(
            "HTTP/1.1 {} Proxy Connect Rejected\r\nConnection: close\r\n\r\n",
            resp_head.status
        );
        let _ = client.write_all(status_line.as_bytes()).await;
    }
    Ok(())
}

async fn handle_port_80_http_relay(
    client: &mut TcpStream,
    client_preread: &mut Vec<u8>,
    fallback_host: &str,
    host_is_fake_ip: bool,
    cfg: &UpstreamBridgeConfig,
) -> Result<()> {
    // Confirmar apertura del túnel local a tun2proxy para recibir la petición HTTP real del cliente.
    client
        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
        .await?;

    let (client_req, body_preread) = timeout(
        Duration::from_secs(10),
        read_http_request_head_with_buffer(client, std::mem::take(client_preread)),
    )
    .await
    .context("Timeout leyendo petición HTTP en puerto 80")??;

    let resolved_host = client_req
        .header_value("Host")
        .map(|h| h.split(':').next().unwrap_or(h).trim().to_string())
        .filter(|h| !h.is_empty() && !is_virtual_dns_host(h))
        .or_else(|| (!host_is_fake_ip).then(|| fallback_host.to_string()))
        .ok_or_else(|| anyhow!("Petición HTTP en puerto 80 sin cabecera Host válida"))?;

    let absolute_uri = if client_req.target.starts_with("http://")
        || client_req.target.starts_with("https://")
    {
        client_req.target.clone()
    } else if client_req.target.starts_with('/') {
        format!("http://{resolved_host}{}", client_req.target)
    } else {
        format!("http://{resolved_host}/{}", client_req.target)
    };

    let mut upstream = connect_to_upstream_proxy(&cfg.proxy_addrs, cfg.bind_iface.as_deref()).await?;

    match cfg.proxy.auth_method {
        ProxyAuthMethod::None => {
            let serialized = build_proxied_http_request(&client_req, &absolute_uri, None, true);
            upstream.write_all(&serialized).await?;
        }
        ProxyAuthMethod::Basic => {
            let auth = build_basic_auth_header(&cfg.proxy.username, &cfg.proxy.password);
            let serialized =
                build_proxied_http_request(&client_req, &absolute_uri, Some(&auth), true);
            upstream.write_all(&serialized).await?;
        }
        ProxyAuthMethod::Ntlm => {
            // Pre-autenticar la conexión TCP con un HEAD sin cuerpo usando Keep-Alive,
            // drenar el 407 Challenge y enviar la petición real con Type 3 NTLMv2.
            let probe_uri = format!("http://{resolved_host}/");
            let type1_b64 = build_ntlm_negotiate_b64()?;
            let step1 = format!(
                "HEAD {probe_uri} HTTP/1.1\r\nHost: {resolved_host}\r\nProxy-Connection: keep-alive\r\nConnection: keep-alive\r\nProxy-Authorization: NTLM {type1_b64}\r\n\r\n"
            );
            upstream.write_all(step1.as_bytes()).await?;

            let (chal_head, chal_preread) =
                timeout(Duration::from_secs(10), read_http_response_head(&mut upstream)).await??;

            if chal_head.status == 407 {
                let challenge_b64 = extract_ntlm_challenge(&chal_head).ok_or_else(|| {
                    anyhow!("El proxy devolvió 407 en puerto 80 sin desafío NTLM")
                })?;
                drain_http_response_body(&mut upstream, &chal_head, chal_preread, true).await?;

                let type3_b64 = build_ntlm_authenticate_b64(
                    &challenge_b64,
                    &cfg.proxy.username,
                    &cfg.proxy.password,
                    &cfg.workstation,
                )?;
                let auth_val = format!("NTLM {type3_b64}");
                let serialized = build_proxied_http_request(
                    &client_req,
                    &absolute_uri,
                    Some(&auth_val),
                    true,
                );
                upstream.write_all(&serialized).await?;
            } else {
                // El proxy respondió sin requerir desafío NTLM en esta URL; abrimos conexión limpia para la petición real.
                drop(upstream);
                upstream =
                    connect_to_upstream_proxy(&cfg.proxy_addrs, cfg.bind_iface.as_deref()).await?;
                let serialized =
                    build_proxied_http_request(&client_req, &absolute_uri, None, true);
                upstream.write_all(&serialized).await?;
            }
        }
    }

    if !body_preread.is_empty() {
        upstream.write_all(&body_preread).await?;
    }

    // Leemos cabecera de respuesta para detectar posible 407 y transmitir todo al cliente.
    let (resp_head, resp_preread) =
        timeout(Duration::from_secs(15), read_http_response_head(&mut upstream)).await??;
    if resp_head.status == 407 {
        cfg.report_auth_failure();
    } else {
        cfg.ever_authenticated.store(true, Ordering::Relaxed);
    }

    client.write_all(&resp_head.raw_bytes).await?;
    if !resp_preread.is_empty() {
        client.write_all(&resp_preread).await?;
    }

    let _ = tokio::io::copy_bidirectional(client, &mut upstream).await;
    Ok(())
}

fn build_proxied_http_request(
    req: &HttpRequestHead,
    absolute_uri: &str,
    proxy_auth: Option<&str>,
    close_after: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(req.raw_bytes.len() + 256);
    out.extend_from_slice(
        format!("{} {} {}\r\n", req.method, absolute_uri, req.version).as_bytes(),
    );

    for (name, value) in &req.headers {
        if name.eq_ignore_ascii_case("Connection")
            || name.eq_ignore_ascii_case("Proxy-Connection")
            || name.eq_ignore_ascii_case("Proxy-Authorization")
        {
            continue;
        }
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }

    if let Some(auth) = proxy_auth {
        out.extend_from_slice(format!("Proxy-Authorization: {auth}\r\n").as_bytes());
    }

    if close_after {
        out.extend_from_slice(b"Proxy-Connection: close\r\nConnection: close\r\n");
    } else {
        out.extend_from_slice(b"Proxy-Connection: keep-alive\r\nConnection: keep-alive\r\n");
    }

    out.extend_from_slice(b"\r\n");
    out
}

async fn establish_upstream_connect(
    stream: &mut TcpStream,
    authority: &str,
    proxy: &ProxyRuntime,
    workstation: &str,
) -> Result<(HttpResponseHead, Vec<u8>)> {
    match proxy.auth_method {
        ProxyAuthMethod::None => {
            let req = format!(
                "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: keep-alive\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await?;
            timeout(Duration::from_secs(10), read_http_response_head(stream))
                .await
                .context("Timeout esperando respuesta CONNECT del proxy")?
        }
        ProxyAuthMethod::Basic => {
            let auth = build_basic_auth_header(&proxy.username, &proxy.password);
            let req = format!(
                "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Authorization: {auth}\r\nProxy-Connection: keep-alive\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await?;
            timeout(Duration::from_secs(10), read_http_response_head(stream))
                .await
                .context("Timeout esperando respuesta CONNECT Basic del proxy")?
        }
        ProxyAuthMethod::Ntlm => {
            timeout(
                Duration::from_secs(12),
                perform_ntlm_connect_handshake(
                    stream,
                    authority,
                    &proxy.username,
                    &proxy.password,
                    workstation,
                ),
            )
            .await
            .context("Timeout durante negociación NTLMv2 CONNECT con el proxy")?
        }
    }
}

async fn perform_ntlm_connect_handshake(
    stream: &mut TcpStream,
    authority: &str,
    raw_username: &str,
    password: &str,
    workstation: &str,
) -> Result<(HttpResponseHead, Vec<u8>)> {
    let type1_b64 = build_ntlm_negotiate_b64()?;
    let step1_req = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: keep-alive\r\nConnection: keep-alive\r\nProxy-Authorization: NTLM {type1_b64}\r\n\r\n"
    );
    stream.write_all(step1_req.as_bytes()).await?;

    let (step2_head, step2_preread) = read_http_response_head(stream).await?;
    if (200..300).contains(&step2_head.status) || step2_head.status != 407 {
        return Ok((step2_head, step2_preread));
    }

    let challenge_b64 = extract_ntlm_challenge(&step2_head).ok_or_else(|| {
        anyhow!("El proxy respondió HTTP 407 pero no ofreció cabecera 'Proxy-Authenticate: NTLM <challenge>'")
    })?;

    // Drenar por completo el cuerpo del 407 sobre el mismo socket TCP antes de enviar Type 3.
    drain_http_response_body(stream, &step2_head, step2_preread, false).await?;

    let type3_b64 =
        build_ntlm_authenticate_b64(&challenge_b64, raw_username, password, workstation)?;
    let step3_req = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: keep-alive\r\nConnection: keep-alive\r\nProxy-Authorization: NTLM {type3_b64}\r\n\r\n"
    );
    stream
        .write_all(step3_req.as_bytes())
        .await
        .context("El proxy cerró la conexión TCP antes de aceptar el mensaje NTLMv2 Type 3")?;

    read_http_response_head(stream).await
}

pub fn build_basic_auth_header(username: &str, password: &str) -> String {
    let raw = format!("{username}:{password}");
    format!("Basic {}", BASE64_STANDARD.encode(raw.as_bytes()))
}

pub fn parse_ntlm_credentials(raw_user: &str, password: &str) -> ntlmclient::Credentials {
    let trimmed = raw_user.trim();
    let (domain, username) = if let Some((dom, usr)) = trimmed.split_once('\\') {
        (dom.trim().to_string(), usr.trim().to_string())
    } else if let Some((usr, dom)) = trimmed.split_once('@') {
        (dom.trim().to_string(), usr.trim().to_string())
    } else {
        (String::new(), trimmed.to_string())
    };

    ntlmclient::Credentials {
        username,
        password: password.to_string(),
        domain,
    }
}

fn default_ntlm_os_version() -> ntlmclient::OsVersion {
    ntlmclient::OsVersion {
        major_version: 10,
        minor_version: 0,
        build_number: 19045,
        reserved: [0, 0, 0],
        ntlm_revision: 15, // NTLMSSP_REVISION_W2K3 (0x0F)
    }
}

pub fn build_ntlm_negotiate_b64() -> Result<String> {
    // Mensaje Type 1 canónico compatible con MS-NLMP, Squid/Samba winbind, ISA y Fortinet:
    // cabecera de 40 bytes con NEGOTIATE_VERSION (rev 15) y secbuffers vacíos apuntando al offset 40.
    let nego_flags = ntlmclient::Flags::NEGOTIATE_UNICODE
        | ntlmclient::Flags::NEGOTIATE_OEM
        | ntlmclient::Flags::REQUEST_TARGET
        | ntlmclient::Flags::NEGOTIATE_NTLM
        | ntlmclient::Flags::NEGOTIATE_ALWAYS_SIGN
        | ntlmclient::Flags::NEGOTIATE_NTLM2_KEY
        | ntlmclient::Flags::NEGOTIATE_VERSION
        | ntlmclient::Flags::NEGOTIATE_128BIT
        | ntlmclient::Flags::NEGOTIATE_56BIT;

    let mut bytes = Vec::with_capacity(40);
    bytes.extend_from_slice(b"NTLMSSP\0");
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&nego_flags.bits().to_le_bytes());
    // DomainNameFields (len=0, maxlen=0, offset=40)
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.extend_from_slice(&40u32.to_le_bytes());
    // WorkstationFields (len=0, maxlen=0, offset=40)
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.extend_from_slice(&40u32.to_le_bytes());
    // Version (8 bytes)
    bytes.extend_from_slice(&default_ntlm_os_version().to_bytes());

    Ok(BASE64_STANDARD.encode(bytes))
}

pub fn build_ntlm_authenticate_b64(
    challenge_b64: &str,
    raw_username: &str,
    password: &str,
    workstation: &str,
) -> Result<String> {
    let mut challenge_bytes = BASE64_STANDARD
        .decode(challenge_b64.trim())
        .context("Token NTLM Challenge en Base64 inválido")?;

    // Algunos proxies antiguos envían un Type 2 mínimo de 48 bytes (sin los 8 bytes de OsVersion).
    // ntlmclient exige al menos 56 bytes totales (12 + 44), por lo que rellenamos 8 ceros inocuos si falta OsVersion.
    if challenge_bytes.len() >= 48 && challenge_bytes.len() < 56 {
        challenge_bytes.resize(56, 0);
    }

    let parsed = ntlmclient::Message::try_from(challenge_bytes.as_slice())
        .map_err(|e| anyhow!("No se pudo decodificar NTLM Challenge del proxy: {e}"))?;

    let challenge_msg = match parsed {
        ntlmclient::Message::Challenge(c) => c,
        other => bail!("Se esperaba mensaje NTLM Type 2 (Challenge), se recibió: {other:?}"),
    };

    let creds = parse_ntlm_credentials(raw_username, password);
    let target_info_bytes: Vec<u8> = challenge_msg
        .target_information
        .iter()
        .flat_map(|entry| entry.to_bytes())
        .collect();

    let challenge_response = if !target_info_bytes.is_empty() {
        ntlmclient::respond_challenge_ntlm_v2(
            challenge_msg.challenge,
            &target_info_bytes,
            ntlmclient::get_ntlm_time(),
            &creds,
        )
    } else if challenge_msg
        .flags
        .contains(ntlmclient::Flags::NEGOTIATE_NTLM2_KEY)
    {
        ntlmclient::respond_challenge_ntlm_v1_extended(challenge_msg.challenge, &creds)
    } else {
        ntlmclient::respond_challenge_ntlm_v2(
            challenge_msg.challenge,
            &[],
            ntlmclient::get_ntlm_time(),
            &creds,
        )
    };

    let encoding_flag = if challenge_msg
        .flags
        .contains(ntlmclient::Flags::NEGOTIATE_UNICODE)
    {
        ntlmclient::Flags::NEGOTIATE_UNICODE
    } else {
        ntlmclient::Flags::NEGOTIATE_OEM
    };

    let echoed_mask = ntlmclient::Flags::REQUEST_TARGET
        | ntlmclient::Flags::NEGOTIATE_ALWAYS_SIGN
        | ntlmclient::Flags::NEGOTIATE_NTLM2_KEY
        | ntlmclient::Flags::NEGOTIATE_TARGET_INFO
        | ntlmclient::Flags::NEGOTIATE_128BIT
        | ntlmclient::Flags::NEGOTIATE_56BIT;

    let auth_flags = encoding_flag
        | ntlmclient::Flags::NEGOTIATE_NTLM
        | ntlmclient::Flags::NEGOTIATE_VERSION
        | (challenge_msg.flags & echoed_mask);

    let auth_msg = ntlmclient::Message::Authenticate(ntlmclient::AuthenticateMessage {
        lm_response: challenge_response.lm_response,
        ntlm_response: challenge_response.ntlm_response,
        domain_name: creds.domain,
        user_name: creds.username,
        workstation_name: workstation.to_string(),
        session_key: challenge_response.session_key,
        flags: auth_flags,
        os_version: default_ntlm_os_version(),
    });
    let auth_bytes = auth_msg
        .to_bytes()
        .map_err(|e| anyhow!("Error serializando mensaje NTLMv2 Authenticate: {e:?}"))?;

    Ok(BASE64_STANDARD.encode(auth_bytes))
}

async fn connect_to_upstream_proxy(
    addrs: &[SocketAddr],
    bind_iface: Option<&str>,
) -> Result<TcpStream> {
    let mut last_err = None;

    for &addr in addrs {
        let socket = match addr {
            SocketAddr::V4(_) => TcpSocket::new_v4()?,
            SocketAddr::V6(_) => TcpSocket::new_v6()?,
        };
        let _ = socket.set_nodelay(true);

        #[cfg(target_os = "linux")]
        if let Some(iface) = bind_iface {
            if !iface.is_empty() && iface != "lo" {
                bind_socket_to_interface(&socket, iface);
            }
        }

        match timeout(Duration::from_secs(6), socket.connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(err)) => last_err = Some(anyhow!(err)),
            Err(_) => last_err = Some(anyhow!("timeout conectando a {addr}")),
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow!("No hay direcciones de proxy disponibles")))
}

#[cfg(target_os = "linux")]
fn bind_socket_to_interface(socket: &TcpSocket, iface: &str) {
    if let Ok(c_iface) = CString::new(iface) {
        let bytes = c_iface.as_bytes_with_nul();
        unsafe {
            let _ = libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_BINDTODEVICE,
                bytes.as_ptr() as *const libc::c_void,
                bytes.len() as libc::socklen_t,
            );
        }
    }
}

// ─── Utilidades HTTP y TLS SNI ───────────────────────────────────────────────

#[derive(Debug, Clone)]
struct HttpRequestHead {
    method: String,
    target: String,
    version: String,
    headers: Vec<(String, String)>,
    raw_bytes: Vec<u8>,
}

impl HttpRequestHead {
    fn header_value(&self, key: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone)]
struct HttpResponseHead {
    status: u16,
    headers: Vec<(String, String)>,
    raw_bytes: Vec<u8>,
}

impl HttpResponseHead {
    fn header_value(&self, key: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }
}

const MAX_HTTP_HEADER_SIZE: usize = 64 * 1024;

async fn read_http_request_head(stream: &mut TcpStream) -> Result<(HttpRequestHead, Vec<u8>)> {
    read_http_request_head_with_buffer(stream, Vec::new()).await
}

async fn read_http_request_head_with_buffer(
    stream: &mut TcpStream,
    initial: Vec<u8>,
) -> Result<(HttpRequestHead, Vec<u8>)> {
    let (head_bytes, preread) = read_until_double_crlf(stream, initial).await?;
    let head_str = String::from_utf8_lossy(&head_bytes);
    let mut lines = head_str.split("\r\n");

    let req_line = lines
        .next()
        .ok_or_else(|| anyhow!("Línea de solicitud HTTP vacía"))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| anyhow!("Método HTTP ausente"))?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| anyhow!("Destino HTTP ausente"))?
        .to_string();
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, val)) = line.split_once(':') {
            headers.push((name.trim().to_string(), val.trim().to_string()));
        }
    }

    Ok((
        HttpRequestHead {
            method,
            target,
            version,
            headers,
            raw_bytes: head_bytes,
        },
        preread,
    ))
}

async fn read_http_response_head(stream: &mut TcpStream) -> Result<(HttpResponseHead, Vec<u8>)> {
    let (head_bytes, preread) = read_until_double_crlf(stream, Vec::new()).await?;
    let head_str = String::from_utf8_lossy(&head_bytes);
    let mut lines = head_str.split("\r\n");

    let status_line = lines
        .next()
        .ok_or_else(|| anyhow!("Respuesta HTTP vacía desde el proxy"))?;
    let mut parts = status_line.split_whitespace();
    let _http_ver = parts
        .next()
        .ok_or_else(|| anyhow!("Versión HTTP inválida en respuesta del proxy"))?;
    let status: u16 = parts
        .next()
        .ok_or_else(|| anyhow!("Código de estado HTTP ausente en respuesta del proxy"))?
        .parse()
        .context("Código de estado HTTP no numérico desde el proxy")?;

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, val)) = line.split_once(':') {
            headers.push((name.trim().to_string(), val.trim().to_string()));
        }
    }

    Ok((
        HttpResponseHead {
            status,
            headers,
            raw_bytes: head_bytes,
        },
        preread,
    ))
}

async fn read_until_double_crlf(
    stream: &mut TcpStream,
    mut buf: Vec<u8>,
) -> Result<(Vec<u8>, Vec<u8>)> {
    if let Some(pos) = find_header_end(&buf) {
        let preread = buf.split_off(pos);
        return Ok((buf, preread));
    }

    let mut chunk = [0u8; 2048];
    loop {
        if buf.len() > MAX_HTTP_HEADER_SIZE {
            bail!("Cabecera HTTP excede el límite de {MAX_HTTP_HEADER_SIZE} bytes");
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            bail!("Conexión cerrada inesperadamente leyendo cabeceras HTTP");
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&buf) {
            let preread = buf.split_off(pos);
            return Ok((buf, preread));
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|idx| idx + 4)
}

fn extract_ntlm_challenge(head: &HttpResponseHead) -> Option<String> {
    for (name, value) in &head.headers {
        if !name.eq_ignore_ascii_case("Proxy-Authenticate") {
            continue;
        }
        let trimmed = value.trim();
        if trimmed.len() > 5 && trimmed[..5].eq_ignore_ascii_case("NTLM ") {
            let token = trimmed[5..].trim();
            if !token.is_empty() {
                return Some(token.to_string());
            }
        }
    }
    None
}

async fn drain_http_response_body(
    stream: &mut TcpStream,
    head: &HttpResponseHead,
    mut preread: Vec<u8>,
    was_head_request: bool,
) -> Result<()> {
    if was_head_request {
        return Ok(());
    }

    if let Some(te) = head.header_value("Transfer-Encoding") {
        if te.to_ascii_lowercase().contains("chunked") {
            return drain_chunked_body(stream, &mut preread).await;
        }
    }

    if let Some(cl_raw) = head.header_value("Content-Length") {
        if let Ok(content_len) = cl_raw.trim().parse::<usize>() {
            if preread.len() >= content_len {
                return Ok(());
            }
            let mut remaining = content_len - preread.len();
            let mut discard = [0u8; 4096];
            while remaining > 0 {
                let to_read = remaining.min(discard.len());
                let n = stream.read(&mut discard[..to_read]).await?;
                if n == 0 {
                    bail!("El proxy cerró el socket TCP mientras se drenaba el cuerpo del 407");
                }
                remaining -= n;
            }
        }
    }

    Ok(())
}

async fn drain_chunked_body(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Result<()> {
    let mut tmp = [0u8; 2048];
    loop {
        let line_end = loop {
            if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
                break pos;
            }
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                bail!("EOF inesperado leyendo tamaño de chunk HTTP");
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let size_line = String::from_utf8_lossy(&buf[..line_end]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size =
            usize::from_str_radix(size_hex, 16).context("Tamaño de chunk hexadecimal inválido")?;
        buf.drain(..line_end + 2);

        if chunk_size == 0 {
            // Consumir CRLF final (y posibles trailers) hasta \r\n
            while !buf.starts_with(b"\r\n") {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    buf.drain(..pos + 4);
                    return Ok(());
                }
                if buf.len() >= 2 && &buf[..2] == b"\r\n" {
                    break;
                }
                let n = stream.read(&mut tmp).await?;
                if n == 0 {
                    return Ok(());
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            if buf.len() >= 2 {
                buf.drain(..2);
            }
            return Ok(());
        }

        let needed = chunk_size + 2; // datos + \r\n
        while buf.len() < needed {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                bail!("EOF inesperado drenando datos de chunk HTTP");
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        buf.drain(..needed);
    }
}

fn parse_host_port(target: &str, default_port: u16) -> Result<(String, u16)> {
    let trimmed = target.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((ipv6, after)) = rest.split_once(']') {
            let port = after
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok())
                .unwrap_or(default_port);
            return Ok((ipv6.to_string(), port));
        }
    }

    if let Some((host, port_str)) = trimmed.rsplit_once(':') {
        if let Ok(port) = port_str.parse::<u16>() {
            return Ok((host.to_string(), port));
        }
    }

    Ok((trimmed.to_string(), default_port))
}

fn format_authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn is_virtual_dns_host(host: &str) -> bool {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        let octets = ip.octets();
        return octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
    }
    false
}

/// Extrae el Server Name Indication (SNI) de un registro TLS ClientHello sin descifrar nada.
pub fn extract_tls_sni(buf: &[u8]) -> Option<String> {
    // Registro TLS Handshake (0x16), versión mayor 0x03
    if buf.len() < 43 || buf[0] != 0x16 || buf[1] != 0x03 {
        return None;
    }
    let record_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
    let record_end = (5 + record_len).min(buf.len());
    let hs = &buf[5..record_end];

    // HandshakeType ClientHello == 0x01
    if hs.len() < 38 || hs[0] != 0x01 {
        return None;
    }

    // 1 (type) + 3 (len) + 2 (client_version) + 32 (random) = 38
    let mut pos = 38;
    if pos >= hs.len() {
        return None;
    }
    let session_id_len = hs[pos] as usize;
    pos += 1 + session_id_len;

    if pos + 2 > hs.len() {
        return None;
    }
    let cipher_suites_len = u16::from_be_bytes([hs[pos], hs[pos + 1]]) as usize;
    pos += 2 + cipher_suites_len;

    if pos + 1 > hs.len() {
        return None;
    }
    let comp_methods_len = hs[pos] as usize;
    pos += 1 + comp_methods_len;

    if pos + 2 > hs.len() {
        return None;
    }
    let extensions_len = u16::from_be_bytes([hs[pos], hs[pos + 1]]) as usize;
    pos += 2;
    let ext_end = (pos + extensions_len).min(hs.len());

    while pos + 4 <= ext_end {
        let ext_type = u16::from_be_bytes([hs[pos], hs[pos + 1]]);
        let ext_len = u16::from_be_bytes([hs[pos + 2], hs[pos + 3]]) as usize;
        pos += 4;
        if pos + ext_len > ext_end {
            break;
        }
        // server_name extension == 0x0000
        if ext_type == 0x0000 && ext_len >= 5 {
            let sni_data = &hs[pos..pos + ext_len];
            let list_len = u16::from_be_bytes([sni_data[0], sni_data[1]]) as usize;
            let mut sni_pos = 2;
            let sni_end = (2 + list_len).min(sni_data.len());
            while sni_pos + 3 <= sni_end {
                let name_type = sni_data[sni_pos];
                let name_len =
                    u16::from_be_bytes([sni_data[sni_pos + 1], sni_data[sni_pos + 2]]) as usize;
                sni_pos += 3;
                if sni_pos + name_len > sni_end {
                    break;
                }
                if name_type == 0x00 {
                    if let Ok(host) = std::str::from_utf8(&sni_data[sni_pos..sni_pos + name_len]) {
                        if !host.is_empty() {
                            return Some(host.to_string());
                        }
                    }
                }
                sni_pos += name_len;
            }
        }
        pos += ext_len;
    }

    None
}

// ─── Tests Unitarios y de Integración Local (Basic, NTLMv2, Squid :80, SNI) ─

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_ntlm_credentials_formats() {
        let c1 = parse_ntlm_credentials(r"XETID\victor", "secreto");
        assert_eq!(c1.domain, "XETID");
        assert_eq!(c1.username, "victor");
        assert_eq!(c1.password, "secreto");

        let c2 = parse_ntlm_credentials("victor@xetid.cu", "secreto");
        assert_eq!(c2.domain, "xetid.cu");
        assert_eq!(c2.username, "victor");

        let c3 = parse_ntlm_credentials("victor", "secreto");
        assert_eq!(c3.domain, "");
        assert_eq!(c3.username, "victor");
    }

    #[test]
    fn test_parse_physical_default_route_ignores_tun_and_picks_lowest_metric() {
        let sample = "\
default via 10.98.0.1 dev tun0 metric 50
default via 10.12.180.1 dev wlp2s0 proto dhcp src 10.12.181.15 metric 600
default via 10.12.180.1 dev enp3s0 proto dhcp src 10.12.181.20 metric 100
";
        let picked = parse_physical_default_route(sample).expect("route found");
        assert_eq!(picked.iface, "enp3s0");
        assert_eq!(picked.gateway, Some(Ipv4Addr::new(10, 12, 180, 1)));
        assert_eq!(picked.metric, 100);
    }

    #[test]
    fn test_extract_tls_sni_parses_client_hello() {
        let host = b"api.github.com";
        let mut sni_ext = Vec::new();
        let list_len = (1 + 2 + host.len()) as u16;
        sni_ext.extend_from_slice(&list_len.to_be_bytes());
        sni_ext.push(0x00); // host_name
        sni_ext.extend_from_slice(&(host.len() as u16).to_be_bytes());
        sni_ext.extend_from_slice(host);

        let mut exts = Vec::new();
        exts.extend_from_slice(&0x0000u16.to_be_bytes());
        exts.extend_from_slice(&(sni_ext.len() as u16).to_be_bytes());
        exts.extend_from_slice(&sni_ext);

        let mut ch_body = Vec::new();
        ch_body.extend_from_slice(&[0x03, 0x03]); // TLS 1.2
        ch_body.extend_from_slice(&[0u8; 32]); // random
        ch_body.push(0); // session_id len
        ch_body.extend_from_slice(&2u16.to_be_bytes());
        ch_body.extend_from_slice(&[0x13, 0x01]); // cipher suite
        ch_body.push(1); // compression len
        ch_body.push(0);
        ch_body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        ch_body.extend_from_slice(&exts);

        let mut hs = vec![0x01]; // ClientHello
        let ch_len = ch_body.len() as u32;
        hs.push(((ch_len >> 16) & 0xff) as u8);
        hs.push(((ch_len >> 8) & 0xff) as u8);
        hs.push((ch_len & 0xff) as u8);
        hs.extend_from_slice(&ch_body);

        let mut record = vec![0x16, 0x03, 0x01];
        record.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        record.extend_from_slice(&hs);

        assert_eq!(extract_tls_sni(&record).as_deref(), Some("api.github.com"));
    }

    #[tokio::test]
    async fn test_ntlmv2_keepalive_connect_and_squid_port80_fallback() {
        let server_challenge: [u8; 8] = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];

        // Mock de proxy corporativo Squid:
        // - Exige NTLMv2 con múltiples cabeceras Proxy-Authenticate (Negotiate + NTLM) y cuerpo HTML en 407
        // - Verifica que Type 1 y Type 3 lleguen en LA MISMA conexión TCP (Keep-Alive)
        // - Bloquea CONNECT :80 con 403 (!SSL_ports), pero permite GET http://... en :80 y CONNECT en :443
        let mock_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_proxy_addr = mock_proxy.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = mock_proxy.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut conn_authenticated = false;
                    let mut challenge_issued_on_this_tcp_conn = false;

                    loop {
                        let Ok((req, _)) = read_http_request_head(&mut sock).await else {
                            break;
                        };

                        if !conn_authenticated {
                            let auth_hdr = req.header_value("Proxy-Authorization").unwrap_or("");
                            if let Some(token) = auth_hdr.strip_prefix("NTLM ") {
                                let raw = BASE64_STANDARD.decode(token.trim()).unwrap();
                                assert!(raw.starts_with(b"NTLMSSP\0"));
                                let msg_type =
                                    u32::from_le_bytes(raw[8..12].try_into().unwrap());
                                match msg_type {
                                    1 => {
                                        assert_eq!(raw.len(), 40);
                                        challenge_issued_on_this_tcp_conn = true;
                                        let chal = ntlmclient::Message::Challenge(
                                            ntlmclient::ChallengeMessage {
                                                target_name: "CORP".into(),
                                                flags: ntlmclient::Flags::NEGOTIATE_UNICODE
                                                    | ntlmclient::Flags::NEGOTIATE_NTLM
                                                    | ntlmclient::Flags::NEGOTIATE_TARGET_INFO,
                                                challenge: server_challenge,
                                                context: (0, 0),
                                                target_information: vec![
                                                    ntlmclient::TargetInfoEntry::from_string(
                                                        ntlmclient::TargetInfoType::NtDomain,
                                                        "CORP",
                                                    ),
                                                    ntlmclient::TargetInfoEntry {
                                                        entry_type:
                                                            ntlmclient::TargetInfoType::Terminator,
                                                        data: Vec::new(),
                                                    },
                                                ],
                                                os_version: Default::default(),
                                            },
                                        );
                                        let chal_b64 =
                                            BASE64_STANDARD.encode(chal.to_bytes().unwrap());
                                        let body = b"<html>407 Auth Required</html>";
                                        let resp = format!(
                                            "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Negotiate\r\nProxy-Authenticate: NTLM {chal_b64}\r\nContent-Length: {}\r\nProxy-Connection: keep-alive\r\n\r\n",
                                            body.len()
                                        );
                                        sock.write_all(resp.as_bytes()).await.unwrap();
                                        sock.write_all(body).await.unwrap();
                                        continue;
                                    }
                                    3 => {
                                        let ntlmclient::Message::Authenticate(auth_msg) =
                                            ntlmclient::Message::try_from(raw.as_slice()).unwrap()
                                        else {
                                            panic!("Type 3 inválido");
                                        };
                                        assert!(
                                            challenge_issued_on_this_tcp_conn,
                                            "Type 3 llegó en un socket TCP distinto!"
                                        );
                                        assert_eq!(auth_msg.domain_name, "CORP");
                                        assert_eq!(auth_msg.user_name, "alice");
                                        assert!(auth_msg.ntlm_response.len() > 24);
                                        conn_authenticated = true;
                                    }
                                    _ => panic!("Mensaje NTLM inesperado"),
                                }
                            } else {
                                sock.write_all(
                                    b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: NTLM\r\nContent-Length: 0\r\n\r\n",
                                )
                                .await
                                .unwrap();
                                continue;
                            }
                        }

                        // Ya autenticado en esta conexión TCP:
                        if req.method == "CONNECT" {
                            if req.target.ends_with(":80") {
                                sock.write_all(
                                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                )
                                .await
                                .unwrap();
                                break;
                            } else {
                                sock.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                                    .await
                                    .unwrap();
                                let mut buf = [0u8; 64];
                                if let Ok(n) = sock.read(&mut buf).await {
                                    if n > 0 {
                                        let _ = sock.write_all(&buf[..n]).await;
                                    }
                                }
                                break;
                            }
                        } else if req.method == "GET" {
                            assert_eq!(req.target, "http://archive.ubuntu.com/InRelease");
                            let payload = b"OK-PORT-80";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            sock.write_all(resp.as_bytes()).await.unwrap();
                            sock.write_all(payload).await.unwrap();
                            break;
                        }
                    }
                });
            }
        });

        let bridge_cfg = Arc::new(UpstreamBridgeConfig {
            proxy: ProxyRuntime {
                name: "Squid NTLM".into(),
                host: "127.0.0.1".into(),
                port: mock_proxy_addr.port(),
                auth_method: ProxyAuthMethod::Ntlm,
                username: r"CORP\alice".into(),
                password: "StrongPassword123!".into(),
            },
            proxy_addrs: vec![mock_proxy_addr],
            bind_iface: None,
            workstation: "TEST-PC".into(),
            port_80_relay_mode: AtomicBool::new(false),
            ever_authenticated: AtomicBool::new(false),
            fatal_auth_error_reported: AtomicBool::new(false),
            log: Arc::new(|_, _| {}),
            shutdown: CancellationToken::new(),
            fatal_error: Mutex::new(None),
        });

        verify_upstream_preflight(&bridge_cfg)
            .await
            .expect("preflight NTLMv2 debe pasar");

        let bridge_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bridge_addr = bridge_listener.local_addr().unwrap();
        let shutdown = bridge_cfg.shutdown.clone();
        let cfg_clone = Arc::clone(&bridge_cfg);
        tokio::spawn(async move {
            run_local_http_bridge(bridge_listener, cfg_clone, shutdown).await;
        });

        // Prueba 1: Túnel HTTPS en puerto 443 sobre NTLMv2
        {
            let mut c = TcpStream::connect(bridge_addr).await.unwrap();
            c.write_all(b"CONNECT github.com:443 HTTP/1.1\r\nHost: github.com:443\r\n\r\n")
                .await
                .unwrap();
            let (resp, _) = read_http_response_head(&mut c).await.unwrap();
            assert_eq!(resp.status, 200);
            c.write_all(b"PING-TLS").await.unwrap();
            let mut echo = [0u8; 8];
            c.read_exact(&mut echo).await.unwrap();
            assert_eq!(&echo, b"PING-TLS");
        }

        // Prueba 2: Tráfico HTTP plano en puerto 80 cuando Squid rechaza CONNECT :80 con 403
        {
            let mut c = TcpStream::connect(bridge_addr).await.unwrap();
            c.write_all(
                b"CONNECT archive.ubuntu.com:80 HTTP/1.1\r\nHost: archive.ubuntu.com:80\r\n\r\n",
            )
            .await
            .unwrap();
            let (tunnel_resp, _) = read_http_response_head(&mut c).await.unwrap();
            assert_eq!(tunnel_resp.status, 200);

            c.write_all(
                b"GET /InRelease HTTP/1.1\r\nHost: archive.ubuntu.com\r\nUser-Agent: apt\r\n\r\n",
            )
            .await
            .unwrap();
            let (http_resp, mut body) = read_http_response_head(&mut c).await.unwrap();
            assert_eq!(http_resp.status, 200);
            c.read_to_end(&mut body).await.unwrap();
            assert_eq!(body, b"OK-PORT-80");
        }

        bridge_cfg.shutdown.cancel();
    }
}
