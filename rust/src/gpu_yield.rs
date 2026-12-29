//! Services that give their GPU memory back when another service needs it (task-3945).
//!
//! A service is marked with `gpuUnloadUrl`, a loopback address that frees its memory. Before the
//! manager refuses a start for lack of memory, it asks the marked services on that card to unload.
//! A service that gave way is not started again while the other one starts, and for
//! `HOLD_AFTER_START` after that.

use crate::error::{AppError, AppResult};
use crate::gpu::short_cards;
use crate::logging::append_service_event;
use crate::models::{GpuYieldView, ServiceRow};
use crate::service::AppState;
use parking_lot::Mutex;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

/// How long a service that gave way stays off the card after the other service has started.
const HOLD_AFTER_START: Duration = Duration::from_secs(60);
/// How long the other service may take to open its port before its start counts as over.
const START_LIMIT: Duration = Duration::from_secs(180);
/// After this long a hold ends even when nobody reported the end of the start, so that no service stays held back for good.
const HOLD_LIMIT: Duration = Duration::from_secs(300);
/// How long the memory may take to come back after the unload requests.
const MEMORY_WAIT: Duration = Duration::from_secs(15);
/// How often the memory and the port are looked at.
const POLL: Duration = Duration::from_millis(500);
/// How long one unload request may take.
const UNLOAD_LIMIT: Duration = Duration::from_secs(10);

/// One service that gave way, and the service it gave way to.
#[derive(Clone, Debug)]
struct GpuYield {
    view: GpuYieldView,
    asked_at: Instant,
    /// When the hold ends, or None while the other service still starts.
    ends_at: Option<Instant>,
}

/// The services that gave way and may not start yet. It lives in memory only: after a restart of
/// the manager nothing is held back.
#[derive(Default)]
pub struct GpuYields(Mutex<Vec<GpuYield>>);

impl GpuYields {
    /// Holds a service back until `finish` is called for the service it gave way to.
    fn begin(&self, holder: &ServiceRow, asking: &ServiceRow) {
        let mut entries = self.0.lock();
        entries.retain(|entry| entry.view.service_id != holder.id);
        entries.push(GpuYield { view: GpuYieldView { service_id: holder.id.clone(), service_name: holder.name.clone(), for_service_id: asking.id.clone(), for_service_name: asking.name.clone(), until: None }, asked_at: Instant::now(), ends_at: None });
    }

    /// Lets a service start again at once, for one that could not be asked.
    fn cancel(&self, holder_id: &str) { self.0.lock().retain(|entry| entry.view.service_id != holder_id); }

    /// Whether the start of a service is what others gave way to and wait for.
    fn has_pending_for(&self, asking_id: &str) -> bool { self.0.lock().iter().any(|entry| entry.view.for_service_id == asking_id && entry.ends_at.is_none()) }

    /// Starts the last part of the hold, once the start of the other service is over.
    fn finish(&self, asking_id: &str, hold: Duration) {
        let until = (chrono::Utc::now() + hold).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        for entry in self.0.lock().iter_mut().filter(|entry| entry.view.for_service_id == asking_id && entry.ends_at.is_none()) {
            entry.ends_at = Some(Instant::now() + hold);
            entry.view.until = Some(until.clone());
        }
    }

    /// Returns the holds that count now and forgets the ones that are over.
    pub fn active(&self) -> Vec<GpuYieldView> {
        let mut entries = self.0.lock();
        entries.retain(|entry| Instant::now() < entry.ends_at.unwrap_or(entry.asked_at + HOLD_LIMIT));
        entries.iter().map(|entry| entry.view.clone()).collect()
    }
}

impl AppState {
    /// Refuses the start of a service that has just given its memory to another one.
    pub fn assert_not_yielding(&self, service: &ServiceRow) -> AppResult<()> {
        let Some(held) = self.gpu_yields.active().into_iter().find(|entry| entry.service_id == service.id) else { return Ok(()) };
        let until = held.until.map(|value| format!("until {value}")).unwrap_or_else(|| format!("while {} starts, and for {} s after", held.for_service_name, HOLD_AFTER_START.as_secs()));
        Err(AppError::Conflict(format!("Cannot start {}: it gave its GPU memory to {} and stays off the card {until}.", service.name, held.for_service_name)))
    }

    /// Asks the marked services to unload when a card has too little memory for a start, and waits for the memory.
    ///
    /// It decides nothing itself: the memory check that follows does. Without a shortage it asks nobody.
    /// @param service - the service that is about to start
    /// @param registered - its card in the active profile
    pub async fn make_room(&self, service: &ServiceRow, registered: Option<&str>) -> AppResult<()> {
        let short = short_cards(service, registered).await;
        if short.is_empty() { return Ok(()); }
        let mut asked = false;
        for holder in self.running_marked_services(&short, &service.id)? { asked |= self.ask_to_unload(&holder, service).await; }
        let deadline = Instant::now() + MEMORY_WAIT;
        while asked && Instant::now() < deadline && !short_cards(service, registered).await.is_empty() { sleep(POLL).await; }
        Ok(())
    }

    /// Asks one marked service to unload and holds it back. Returns whether it agreed.
    async fn ask_to_unload(&self, holder: &ServiceRow, asking: &ServiceRow) -> bool {
        let url = holder.gpu_unload_url.as_deref().unwrap_or_default();
        self.gpu_yields.begin(holder, asking);
        let outcome = post_unload(url).await;
        let note = match &outcome {
            Ok(()) => format!("Asked to give its GPU memory back, because {} needs it to start.", asking.name),
            Err(error) => format!("Asked to give its GPU memory back for {}, and that failed: {error}", asking.name),
        };
        let _ = append_service_event(&self.config.runtime_root, &holder.id, &note);
        let _ = append_service_event(&self.config.runtime_root, &asking.id, &format!("{}: {note}", holder.name));
        if outcome.is_err() { self.gpu_yields.cancel(&holder.id); }
        outcome.is_ok()
    }

    /// Ends the holds of a start in the background: 60 seconds after the service listens, or after a start that failed.
    /// @param service - the service that others gave way to
    /// @param started - whether its process was started
    pub fn end_yields_after_start(&self, service: &ServiceRow, started: bool) {
        if !self.gpu_yields.has_pending_for(&service.id) { return; }
        let (state, service) = (self.clone(), service.clone());
        tokio::spawn(async move {
            let deadline = Instant::now() + START_LIMIT;
            while started && Instant::now() < deadline && state.processes.is_running(&service.id) && !listens(service.port).await { sleep(POLL).await; }
            state.gpu_yields.finish(&service.id, HOLD_AFTER_START);
        });
    }
}

/// Whether something accepts connections on a service's port. A service without a port counts as listening.
async fn listens(port: Option<i64>) -> bool {
    let Some(port) = port.and_then(|value| u16::try_from(value).ok()) else { return true };
    matches!(timeout(Duration::from_secs(2), TcpStream::connect(("127.0.0.1", port))).await, Ok(Ok(_)))
}

/// Splits an unload address into its port and its path. Only plain HTTP on this computer's loopback is accepted.
fn parse_unload_url(url: &str) -> Option<(u16, &str)> {
    let rest = url.strip_prefix("http://127.0.0.1:").or_else(|| url.strip_prefix("http://localhost:"))?;
    let slash = rest.find('/')?;
    let path = &rest[slash..];
    if path.chars().any(|letter| letter.is_whitespace() || letter.is_control()) { return None; }
    Some((rest[..slash].parse().ok().filter(|port| *port != 0)?, path))
}

/// Rejects an unload address that is not on this computer.
pub fn validate_unload_url(url: Option<&str>) -> AppResult<()> {
    if url.is_none_or(|value| parse_unload_url(value).is_some()) { return Ok(()); }
    Err(AppError::BadRequest("gpuUnloadUrl must look like http://127.0.0.1:<port>/<path>".into()))
}

/// Sends the unload request. A service that nothing listens for has nothing to give back and counts as a failure.
async fn post_unload(url: &str) -> Result<(), String> {
    let (port, path) = parse_unload_url(url).ok_or("the unload address is not valid")?;
    let exchange = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        stream.write_all(format!("POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await?;
        let mut head = [0_u8; 12];
        stream.read_exact(&mut head).await?;
        Ok::<_, std::io::Error>(String::from_utf8_lossy(&head).into_owned())
    };
    let head = timeout(UNLOAD_LIMIT, exchange).await.map_err(|_| "no answer in time".to_owned())?.map_err(|error| error.to_string())?;
    if head.get(9..10) == Some("2") { Ok(()) } else { Err(format!("it answered {}", head.get(9..).unwrap_or("nothing"))) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a service with only the fields these tests look at.
    fn service(id: &str) -> ServiceRow {
        ServiceRow { id: id.into(), name: id.into(), description: None, command: "fixture.exe".into(), port: None, no_port: true, wsl: false, cuda_device: None, min_free_vram_mb: None, start_on_boot: false, pid: None, status: "stopped".into(), desired_status: "stopped".into(), created_at: String::new(), updated_at: String::new(), gpu_unload_url: None }
    }

    /// The hold lasts while the other service starts, and for a set time after.
    #[test]
    fn a_hold_lasts_through_the_start_and_a_while_after() {
        let yields = GpuYields::default();
        yields.begin(&service("face"), &service("comfy"));
        assert!(yields.has_pending_for("comfy"));
        assert_eq!(yields.active()[0].until, None);
        yields.finish("other", Duration::ZERO);
        assert_eq!(yields.active().len(), 1);
        yields.finish("comfy", Duration::from_secs(60));
        assert!(!yields.has_pending_for("comfy"));
        assert!(yields.active()[0].until.is_some());
        yields.begin(&service("face"), &service("comfy"));
        yields.finish("comfy", Duration::ZERO);
        assert!(yields.active().is_empty());
    }

    /// Only an address on this computer can be asked to unload.
    #[test]
    fn unload_addresses_are_loopback_only() {
        assert_eq!(parse_unload_url("http://127.0.0.1:8141/unload?force=1"), Some((8141, "/unload?force=1")));
        assert_eq!(parse_unload_url("http://localhost:8141/unload"), Some((8141, "/unload")));
        for url in ["https://127.0.0.1:8141/unload", "http://example.com:80/unload", "http://127.0.0.1:8141", "http://127.0.0.1:0/x", "http://127.0.0.1:80@example.com/x", "http://127.0.0.1:80/a b\r\n"] { assert!(validate_unload_url(Some(url)).is_err(), "{url}"); }
        assert!(validate_unload_url(None).is_ok());
    }

    /// A 2xx answer is an agreement, anything else and a closed port are not.
    #[tokio::test]
    async fn an_unload_request_reports_the_answer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("binding a port");
        let port = listener.local_addr().expect("reading the port").port();
        let server = tokio::spawn(async move {
            for answer in ["200 OK", "403 Forbidden"] {
                let (mut stream, _) = listener.accept().await.expect("accepting");
                let mut request = [0_u8; 512];
                let count = stream.read(&mut request).await.expect("reading");
                assert!(request[..count].starts_with(b"POST /unload?force=1 HTTP/1.1\r\n"));
                stream.write_all(format!("HTTP/1.1 {answer}\r\nContent-Length: 0\r\n\r\n").as_bytes()).await.expect("answering");
            }
        });
        let url = format!("http://127.0.0.1:{port}/unload?force=1");
        assert_eq!(post_unload(&url).await, Ok(()));
        assert_eq!(post_unload(&url).await, Err("it answered 403".into()));
        server.await.expect("the server");
        assert!(post_unload(&url).await.is_err());
    }
}
