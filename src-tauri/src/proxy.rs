//! Proxy trasparente — tunnel ISTA ↔ relay ↔ BMW (via Mac).
//!
//! Nessuna terminazione di protocollo: ISTA e la BMW negoziano HSFZ end-to-end
//! *attraverso* il tubo. Questo lato inoltra soltanto byte grezzi.
//!
//! Portabilità: TCP/UDP ascoltano su 0.0.0.0 (tutte le schede) per default,
//! così funziona su qualunque PC senza scegliere l'adattatore.
//! Robustezza: ogni sessione termina con un `ExitReason` esplicito; tutti i task
//! vengono abortiti in uscita (porte liberate) e lib.rs riconnette in automatico.
//!
//! Contratto di trasporto (condiviso col Mac):
//!   frame binario = [1 byte canale] + byte grezzi   (0x00 TCP | 0x01 UDP)

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{broadcast, mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio::time::{timeout, Duration, Instant, interval};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;
use tauri::{AppHandle, Emitter};
use serde_json::{json, Value};

use crate::state::{AppState, LogEntry, ProxyCommand};

const CH_TCP: u8 = 0x00;
const CH_UDP: u8 = 0x01;

/// Watchdog: se dal relay non arriva nulla per così tanto, la connessione è morta.
const RELAY_SILENCE_MS: u64 = 15_000;
/// Se AutoBridge Mac resta assente così a lungo, la sessione si considera chiusa
/// (il Mac si riconnette da solo con lo stesso codice entro pochi secondi).
const PEER_GRACE_MS: u64 = 180_000;

const R_NONE: u8 = 0;
const R_RELAY_LOST: u8 = 1;
const R_PEER_GONE: u8 = 2;

/// Perché una sessione proxy è terminata (decide se riconnettere).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// L'utente ha premuto Disconnetti.
    UserDisconnect,
    /// Il relay è caduto / connessione morta → riconnessione automatica.
    RelayLost,
    /// AutoBridge Mac ha chiuso la sessione → serve un nuovo codice.
    PeerGone,
}

/// Errore di avvio: `Retry` = transitorio (riprovare), `Fatal` = inutile riprovare.
#[derive(Debug, Clone)]
pub enum ProxyError {
    Retry(String),
    Fatal(String),
}

impl ProxyError {
    pub fn message(&self) -> &str {
        match self { ProxyError::Retry(m) | ProxyError::Fatal(m) => m }
    }
}

/// IP di ascolto effettivo: vuoto / "auto" → tutte le interfacce.
pub fn effective_bind_ip(cfg_ip: &str) -> String {
    let ip = cfg_ip.trim();
    if ip.is_empty() || ip.eq_ignore_ascii_case("auto") { "0.0.0.0".to_string() } else { ip.to_string() }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Aborta tutti i task in uscita: libera socket/porte per la riconnessione.
struct TaskGuard(Vec<JoinHandle<()>>);
impl Drop for TaskGuard {
    fn drop(&mut self) { for h in &self.0 { h.abort(); } }
}

// ── Public entry point ─────────────────────────────────────────────────────

pub async fn run_proxy(
    app:       AppHandle,
    state:     Arc<AppState>,
    cmd_rx:    &mut mpsc::Receiver<ProxyCommand>,
    device_id: &str,
) -> Result<ExitReason, ProxyError> {

    let config = state.config.lock().await.clone();

    if config.session_id.trim().is_empty() {
        return Err(ProxyError::Fatal("Inserisci il codice sessione mostrato da AutoBridge Mac".into()));
    }

    let relay_url  = config.relay_url.trim().to_string();
    let session_id = config.session_id.trim().to_uppercase();
    let bind_ip    = effective_bind_ip(&config.local_bind_ip);
    let tcp_addr   = format!("{}:{}", bind_ip, config.tcp_port);
    // UDP discovery sempre su 0.0.0.0: riceve i broadcast di ISTA su ogni scheda.
    let udp_addr   = format!("0.0.0.0:{}", config.udp_port);

    // ── Porte locali PRIMA del relay: se occupate lo diciamo subito ────────
    let listener = TcpListener::bind(&tcp_addr).await
        .map_err(|e| ProxyError::Retry(format!(
            "Porta TCP {tcp_addr} non disponibile ({e}) — chiudi altri software diagnostici che la usano")))?;
    let udp_sock = Arc::new(
        UdpSocket::bind(&udp_addr).await
            .map_err(|e| ProxyError::Retry(format!("Porta UDP {udp_addr} non disponibile ({e})")))?
    );
    let _ = udp_sock.set_broadcast(true);

    // ── Connessione al relay ───────────────────────────────────────────────
    state.log(&app, LogEntry::info(format!("Connessione al relay: {relay_url}"))).await;

    // Connessione + ingresso nella sessione, interrompibile subito da Disconnetti.
    let setup = async {
        let (ws_stream, _) = timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(&relay_url))
            .await
            .map_err(|_| ProxyError::Retry(format!("Timeout connessione relay {relay_url}")))?
            .map_err(|e| ProxyError::Retry(format!("Relay non raggiungibile: {e}")))?;

        let (mut ws_tx, mut ws_rx) = ws_stream.split();

        let join_msg = json!({
            "type": "join", "platform": "windows",
            "session_id": session_id, "device_id": device_id,
        });
        ws_tx.send(Message::Text(join_msg.to_string().into())).await
            .map_err(|e| ProxyError::Retry(format!("Invio join fallito: {e}")))?;

        // Attendi session_joined (→ true se il Mac è presente)
        let joined: bool = timeout(Duration::from_secs(15), async {
            while let Some(msg) = ws_rx.next().await {
                if let Ok(Message::Text(text)) = msg {
                    if let Ok(val) = serde_json::from_str::<Value>(&text) {
                        match val.get("type").and_then(|t| t.as_str()) {
                            Some("session_joined") => {
                                if let Some(v) = val.get("vin").and_then(|x| x.as_str()) {
                                    if !v.is_empty() { let _ = app.emit("vin_detected", v); }
                                }
                                let online = val.get("peer_online").and_then(|x| x.as_bool()).unwrap_or(true);
                                return Ok(online);
                            }
                            Some("error") => {
                                let reason = val.get("reason").or_else(|| val.get("message"))
                                    .and_then(|r| r.as_str()).unwrap_or("sconosciuto").to_string();
                                // "già occupata" = nostra vecchia connessione non ancora scaduta
                                // sul relay (max 10s): transitorio, si riprova.
                                return Err(if reason.contains("occupata") {
                                    ProxyError::Retry(format!("Relay: {reason}"))
                                } else {
                                    ProxyError::Fatal(format!("Relay: {reason}"))
                                });
                            }
                            _ => {}
                        }
                    }
                }
            }
            Err(ProxyError::Retry("Relay chiuso prima di session_joined".into()))
        }).await
        .map_err(|_| ProxyError::Retry("Timeout attesa sessione relay (15s)".into()))??;
        Ok::<_, ProxyError>((ws_tx, ws_rx, joined))
    };
    let (mut ws_tx, mut ws_rx, peer_online) = tokio::select! {
        r = setup => r?,
        _ = cmd_rx.recv() => {
            state.log(&app, LogEntry::info("Connessione annullata")).await;
            return Ok(ExitReason::UserDisconnect);
        }
    };

    state.log(&app, LogEntry::info(format!("Sessione relay attiva [{session_id}]"))).await;
    // Mac assente al momento dell'ingresso: attesa (si riconnette da solo).
    let peer_off_at = Arc::new(AtomicU64::new(if peer_online { 0 } else { now_ms() }));
    if peer_online {
        state.set_status(&app, "Connected").await;
    } else {
        state.log(&app, LogEntry::warn("AutoBridge Mac non è collegato al momento — attendo che rientri…")).await;
        state.set_status(&app, "WaitingPeer").await;
    }

    let shutdown = Arc::new(AtomicBool::new(false));
    let reason   = Arc::new(AtomicU8::new(R_NONE));
    let last_rx  = Arc::new(AtomicU64::new(now_ms()));
    let mut tasks: Vec<JoinHandle<()>> = Vec::new();

    let (to_relay_tx, mut to_relay_rx) = mpsc::channel::<Vec<u8>>(256);
    let (tcp_bcast, _dummy) = broadcast::channel::<Vec<u8>>(256);
    {
        let mut d = tcp_bcast.subscribe();
        tasks.push(tokio::spawn(async move { while d.recv().await.is_ok() {} }));
    }

    let last_ista_udp: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    state.log(&app, LogEntry::info(format!("UDP discovery in ascolto su {udp_addr}"))).await;

    // Task: ISTA UDP → relay (0x01), con de-duplica: lo stesso broadcast di ISTA
    // arriva una volta per ogni scheda di rete → inoltriamo solo la prima copia.
    {
        let sock     = udp_sock.clone();
        let last     = last_ista_udp.clone();
        let to_relay = to_relay_tx.clone();
        tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            let mut prev: Option<(Vec<u8>, Instant)> = None;
            loop {
                match sock.recv_from(&mut buf).await {
                    Ok((n, from)) if n > 0 => {
                        let data = &buf[..n];
                        if let Some((p, t)) = &prev {
                            if p.as_slice() == data && t.elapsed() < Duration::from_millis(300) {
                                continue;
                            }
                        }
                        prev = Some((data.to_vec(), Instant::now()));
                        *last.lock().await = Some(from);
                        let mut framed = Vec::with_capacity(n + 1);
                        framed.push(CH_UDP);
                        framed.extend_from_slice(data);
                        if to_relay.send(framed).await.is_err() { break; }
                    }
                    Ok(_) => {}
                    // Su Windows recv_from può dare errore transitorio (ICMP port
                    // unreachable → WSAECONNRESET): ignora e continua.
                    Err(_) => { tokio::time::sleep(Duration::from_millis(20)).await; }
                }
            }
        }));
    }

    // ── Task: lettore relay → ISTA (TCP bcast / UDP) ───────────────────────
    {
        let bcast   = tcp_bcast.clone();
        let sock    = udp_sock.clone();
        let last    = last_ista_udp.clone();
        let app_w   = app.clone();
        let st_w    = state.clone();
        let reason  = reason.clone();
        let sd      = shutdown.clone();
        let last_rx = last_rx.clone();
        let peer_off = peer_off_at.clone();
        tasks.push(tokio::spawn(async move {
            let route = |buf: Vec<u8>, bcast: &broadcast::Sender<Vec<u8>>| -> Option<(u8, Vec<u8>)> {
                let (&ch, rest) = buf.split_first()?;
                if ch == CH_TCP { let _ = bcast.send(rest.to_vec()); None } else { Some((ch, rest.to_vec())) }
            };
            while let Some(msg) = ws_rx.next().await {
                last_rx.store(now_ms(), Ordering::Relaxed);
                let text = match msg {
                    Ok(Message::Binary(buf)) => {
                        if let Some((CH_UDP, rest)) = route(buf.to_vec(), &bcast) {
                            if let Some(addr) = *last.lock().await { let _ = sock.send_to(&rest, addr).await; }
                        }
                        continue;
                    }
                    Ok(Message::Text(t)) => t.to_string(),
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => continue,
                };
                let val: Value = match serde_json::from_str(&text) { Ok(v) => v, Err(_) => continue };
                match val.get("type").and_then(|t| t.as_str()) {
                    Some("data") => {
                        if let Some(b64) = val.get("payload").and_then(|p| p.as_str()) {
                            use base64::Engine;
                            if let Ok(buf) = base64::engine::general_purpose::STANDARD.decode(b64) {
                                if let Some((CH_UDP, rest)) = route(buf, &bcast) {
                                    if let Some(addr) = *last.lock().await { let _ = sock.send_to(&rest, addr).await; }
                                }
                            }
                        }
                    }
                    Some("vin") => {
                        if let Some(v) = val.get("vin").and_then(|x| x.as_str()) {
                            if !v.is_empty() {
                                let _ = app_w.emit("vin_detected", v);
                                st_w.log(&app_w, LogEntry::info(format!("Telaio dal Mac: {v}"))).await;
                            }
                        }
                    }
                    Some("peer_disconnected") => {
                        // NON chiudiamo: il Mac si riconnette da solo con lo stesso
                        // codice. Attesa con limite (vedi PEER_GRACE_MS).
                        peer_off.store(now_ms(), Ordering::Relaxed);
                        st_w.log(&app_w, LogEntry::warn(
                            "AutoBridge Mac temporaneamente disconnesso — attendo che rientri…")).await;
                        st_w.set_status(&app_w, "WaitingPeer").await;
                    }
                    Some("peer_connected") => {
                        if peer_off.swap(0, Ordering::Relaxed) != 0 {
                            st_w.log(&app_w, LogEntry::info("AutoBridge Mac di nuovo collegato")).await;
                        }
                        st_w.set_status(&app_w, "Connected").await;
                    }
                    _ => {}
                }
            }
            let _ = reason.compare_exchange(R_NONE, R_RELAY_LOST, Ordering::SeqCst, Ordering::SeqCst);
            sd.store(true, Ordering::Relaxed);
        }));
    }

    // ── Task: scrittore relay + heartbeat ──────────────────────────────────
    {
        let sd     = shutdown.clone();
        let reason = reason.clone();
        let sid    = session_id.clone();
        tasks.push(tokio::spawn(async move {
            let mut hb = interval(Duration::from_secs(2));
            loop {
                tokio::select! {
                    framed = to_relay_rx.recv() => {
                        match framed {
                            Some(bytes) => {
                                if ws_tx.send(Message::Binary(bytes.into())).await.is_err() { break; }
                            }
                            None => break,
                        }
                    }
                    _ = hb.tick() => {
                        let hbm = json!({"type":"heartbeat","session_id":sid});
                        if ws_tx.send(Message::Text(hbm.to_string().into())).await.is_err() { break; }
                    }
                }
            }
            let _ = reason.compare_exchange(R_NONE, R_RELAY_LOST, Ordering::SeqCst, Ordering::SeqCst);
            sd.store(true, Ordering::Relaxed);
            let _ = ws_tx.close().await;
        }));
    }

    // ── TCP listener (ISTA) ────────────────────────────────────────────────
    state.log(&app, LogEntry::info(format!(
        "In attesa di ISTA su {tcp_addr} (TCP) e {udp_addr} (UDP)"
    ))).await;

    let mut guard = TaskGuard(tasks);
    let mut tick = interval(Duration::from_millis(500));

    let exit = loop {
        tokio::select! {
            accept = listener.accept() => {
                match accept {
                    Ok((tcp, peer)) => {
                        state.log(&app, LogEntry::info(format!("ISTA connesso da {peer}"))).await;
                        let to_relay = to_relay_tx.clone();
                        let rx_bcast = tcp_bcast.subscribe();
                        let sd       = shutdown.clone();
                        let app_c    = app.clone();
                        let st_c     = state.clone();
                        guard.0.push(tokio::spawn(async move {
                            handle_ista_client(tcp, peer, to_relay, rx_bcast, sd, app_c, st_c).await;
                        }));
                    }
                    Err(e) => {
                        state.log(&app, LogEntry::warn(format!("TCP accept: {e}"))).await;
                    }
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(ProxyCommand::Disconnect) | None => {
                        state.log(&app, LogEntry::info("Disconnessione richiesta")).await;
                        break ExitReason::UserDisconnect;
                    }
                }
            }
            _ = tick.tick() => {
                // Watchdog: relay muto troppo a lungo = connessione mezza morta.
                if now_ms().saturating_sub(last_rx.load(Ordering::Relaxed)) > RELAY_SILENCE_MS {
                    let _ = reason.compare_exchange(R_NONE, R_RELAY_LOST, Ordering::SeqCst, Ordering::SeqCst);
                    shutdown.store(true, Ordering::Relaxed);
                }
                let off = peer_off_at.load(Ordering::Relaxed);
                if off != 0 && now_ms().saturating_sub(off) > PEER_GRACE_MS {
                    let _ = reason.compare_exchange(R_NONE, R_PEER_GONE, Ordering::SeqCst, Ordering::SeqCst);
                    shutdown.store(true, Ordering::Relaxed);
                }
                if shutdown.load(Ordering::Relaxed) {
                    break match reason.load(Ordering::SeqCst) {
                        R_PEER_GONE => ExitReason::PeerGone,
                        _           => ExitReason::RelayLost,
                    };
                }
            }
        }
    };

    shutdown.store(true, Ordering::Relaxed);
    drop(guard); // abort di tutti i task → porte 6801/6811 liberate
    Ok(exit)
}

// ── Per-client ISTA handler (trasparente) ───────────────────────────────────

async fn handle_ista_client(
    tcp:          tokio::net::TcpStream,
    peer:         SocketAddr,
    to_relay:     mpsc::Sender<Vec<u8>>,
    mut rx_bcast: broadcast::Receiver<Vec<u8>>,
    shutdown:     Arc<AtomicBool>,
    app:          AppHandle,
    state:        Arc<AppState>,
) {
    let _ = tcp.set_nodelay(true); // bassa latenza diagnostica
    let (mut tcp_rx, mut tcp_tx) = tcp.into_split();
    let mut buf = vec![0u8; 65536];

    loop {
        if shutdown.load(Ordering::Relaxed) { break; }
        tokio::select! {
            r = tcp_rx.read(&mut buf) => {
                match r {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut framed = Vec::with_capacity(n + 1);
                        framed.push(CH_TCP);
                        framed.extend_from_slice(&buf[..n]);
                        if to_relay.send(framed).await.is_err() { break; }
                    }
                }
            }
            msg = rx_bcast.recv() => {
                match msg {
                    Ok(bytes) => { if tcp_tx.write_all(&bytes).await.is_err() { break; } }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    state.log(&app, LogEntry::info(format!("ISTA disconnesso: {peer}"))).await;
}
