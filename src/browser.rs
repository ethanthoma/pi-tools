use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const FRAME_BYTES_MAX: usize = 16 * 1024 * 1024;
const REQUEST_BYTES_MAX: usize = 1024 * 1024;
const SNAPSHOT_CHARS_DEFAULT: usize = 16_000;
const SNAPSHOT_CHARS_MAX: usize = 32_000;
const BLOCKED_AD_URLS: &[&str] = &[
    "*doubleclick.net*",
    "*googlesyndication.com*",
    "*googleadservices.com*",
    "*google-analytics.com*",
    "*googletagmanager.com*",
    "*adnxs.com*",
    "*adsrvr.org*",
    "*connect.facebook.net*",
    "*hotjar.com*",
    "*segment.io*",
    "*mixpanel.com*",
    "*sentry.io*",
    "*taboola.com*",
    "*outbrain.com*",
    "*criteo.com*",
    "*pubmatic.com*",
    "*rubiconproject.com*",
    "*openx.net*",
    "*amazon-adsystem.com*",
    "*ads.twitter.com*",
    "*analytics.tiktok.com*",
    "*scorecardresearch.com*",
    "*quantserve.com*",
    "*clarity.ms*",
    "*optimizely.com*",
    "*newrelic.com*",
    "*datadoghq.com*",
];

const LOG_BUFFER_MAX: usize = 200;

#[derive(Deserialize)]
struct Envelope {
    id: u64,
    request: Value,
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Navigate {
        url: String,
        #[serde(default = "default_wait_ms")]
        wait_ms: u64,
        chromium: Option<PathBuf>,
        cdp_url: Option<String>,
        profile_dir: Option<PathBuf>,
        #[serde(default = "default_true")]
        block_ads: bool,
        #[serde(default = "default_true")]
        auto_dismiss_dialogs: bool,
        #[serde(default = "default_true")]
        humanize: bool,
        #[serde(default)]
        enable_console: bool,
    },
    Snapshot {
        #[serde(default = "default_max_chars")]
        max_chars: usize,
    },
    Click {
        #[serde(rename = "ref")]
        ref_id: Option<String>,
        selector: Option<String>,
    },
    Hover {
        #[serde(rename = "ref")]
        ref_id: Option<String>,
        selector: Option<String>,
    },
    Type {
        #[serde(rename = "ref")]
        ref_id: Option<String>,
        selector: Option<String>,
        text: String,
        #[serde(default)]
        submit: bool,
    },
    PressKey {
        key: String,
    },
    Scroll {
        #[serde(default)]
        delta_x: f64,
        #[serde(default = "default_scroll_y")]
        delta_y: f64,
    },
    Wait {
        selector: Option<String>,
        text: Option<String>,
        ms: Option<u64>,
        #[serde(default = "default_wait_timeout_ms")]
        timeout_ms: u64,
    },
    Eval {
        expression: String,
    },
    Screenshot {
        #[serde(default)]
        full_page: bool,
    },
    Console {
        #[serde(default)]
        clear: bool,
    },
    Network {
        #[serde(default)]
        clear: bool,
    },
    Dialog {
        #[serde(default = "default_true")]
        accept: bool,
        prompt_text: Option<String>,
    },
    Tabs,
    NewTab {
        #[serde(default = "default_blank")]
        url: String,
    },
    SwitchTab {
        target_id: String,
    },
    CloseTab {
        target_id: String,
    },
    Back,
    Forward,
    Reload {
        #[serde(default)]
        ignore_cache: bool,
    },
    Viewport {
        width: u32,
        height: u32,
        #[serde(default)]
        mobile: bool,
    },
    Frames,
    Close,
}

fn default_wait_ms() -> u64 {
    3000
}
fn default_wait_timeout_ms() -> u64 {
    10_000
}
fn default_max_chars() -> usize {
    SNAPSHOT_CHARS_DEFAULT
}
fn default_scroll_y() -> f64 {
    500.0
}
fn default_true() -> bool {
    true
}
fn default_blank() -> String {
    "about:blank".to_owned()
}

fn main() {
    if let Err(error) = serve() {
        eprintln!("pi-browser: {error}");
        std::process::exit(1);
    }
}

fn serve() -> io::Result<()> {
    let mut reader = BufReader::new(io::stdin().lock());
    let mut stdout = io::stdout().lock();
    let mut line = Vec::new();
    let mut session: Option<CdpSession> = None;

    loop {
        line.clear();
        let read = reader
            .by_ref()
            .take((REQUEST_BYTES_MAX + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        let reply = if read > REQUEST_BYTES_MAX || line.last() != Some(&b'\n') {
            json!({"id": 0, "ok": false, "error": "Request exceeds 1 MiB"})
        } else {
            reply_to(&mut session, &line)
        };
        serde_json::to_writer(&mut stdout, &reply)?;
        stdout.write_all(b"\n")?;
        stdout.flush()?;
    }
    Ok(())
}

fn reply_to(session: &mut Option<CdpSession>, line: &[u8]) -> Value {
    let envelope = match serde_json::from_slice::<Envelope>(line) {
        Ok(envelope) => envelope,
        Err(error) => return json!({"id": 0, "ok": false, "error": error.to_string()}),
    };
    let result = serde_json::from_value(envelope.request)
        .map_err(io::Error::other)
        .and_then(|request| dispatch(session, request));
    match result {
        Ok(value) => json!({"id": envelope.id, "ok": true, "value": value}),
        Err(error) => {
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::WouldBlock
            ) {
                // Never replay a command. A later navigate opens a fresh connection.
                session.take();
            }
            json!({"id": envelope.id, "ok": false, "error": error.to_string()})
        }
    }
}

fn require_session(session: &mut Option<CdpSession>) -> io::Result<&mut CdpSession> {
    session
        .as_mut()
        .ok_or_else(|| io::Error::other("No active browser session. Call navigate first."))
}

fn dispatch(session: &mut Option<CdpSession>, request: Request) -> io::Result<Value> {
    match request {
        Request::Close => {
            session.take();
            Ok(json!({"kind": "closed"}))
        }
        Request::Navigate {
            url,
            wait_ms,
            chromium,
            cdp_url,
            profile_dir,
            block_ads,
            auto_dismiss_dialogs,
            humanize,
            enable_console,
        } => {
            if session.is_none() {
                *session = Some(CdpSession::open(
                    chromium,
                    cdp_url,
                    profile_dir,
                    block_ads,
                    auto_dismiss_dialogs,
                    humanize,
                    enable_console,
                )?);
            } else {
                let active = require_session(session)?;
                active.auto_dismiss_dialogs = auto_dismiss_dialogs;
                active.humanize = humanize;
                if enable_console && !active.runtime_enabled {
                    let _ = active.call("Runtime.enable", json!({}))?;
                    active.runtime_enabled = true;
                }
                if active.block_ads != block_ads {
                    active.block_ads = block_ads;
                    active.apply_adblock()?;
                }
            }
            require_session(session)?.navigate(&url, wait_ms.min(30_000))
        }
        Request::Snapshot { max_chars } => {
            require_session(session)?.snapshot(max_chars.clamp(256, SNAPSHOT_CHARS_MAX))
        }
        Request::Click { ref_id, selector } => {
            require_session(session)?.click(ref_id.as_deref(), selector.as_deref())
        }
        Request::Hover { ref_id, selector } => {
            require_session(session)?.hover(ref_id.as_deref(), selector.as_deref())
        }
        Request::Type {
            ref_id,
            selector,
            text,
            submit,
        } => require_session(session)?.type_text(
            ref_id.as_deref(),
            selector.as_deref(),
            &text,
            submit,
        ),
        Request::PressKey { key } => require_session(session)?.press_key(&key),
        Request::Scroll { delta_x, delta_y } => require_session(session)?.scroll(delta_x, delta_y),
        Request::Wait {
            selector,
            text,
            ms,
            timeout_ms,
        } => require_session(session)?.wait(
            selector.as_deref(),
            text.as_deref(),
            ms,
            timeout_ms.min(30_000),
        ),
        Request::Eval { expression } => require_session(session)?.eval(&expression),
        Request::Screenshot { full_page } => require_session(session)?.screenshot(full_page),
        Request::Console { clear } => require_session(session)?.console(clear),
        Request::Network { clear } => require_session(session)?.network(clear),
        Request::Dialog {
            accept,
            prompt_text,
        } => require_session(session)?.dialog(accept, prompt_text.as_deref()),
        Request::Tabs => require_session(session)?.tabs(),
        Request::NewTab { url } => require_session(session)?.new_tab(&url),
        Request::SwitchTab { target_id } => require_session(session)?.switch_tab(&target_id),
        Request::CloseTab { target_id } => require_session(session)?.close_tab(&target_id),
        Request::Frames => require_session(session)?.frames(),
        Request::Back => require_session(session)?.history(-1),
        Request::Forward => require_session(session)?.history(1),
        Request::Reload { ignore_cache } => require_session(session)?.reload(ignore_cache),
        Request::Viewport {
            width,
            height,
            mobile,
        } => require_session(session)?.viewport(width, height, mobile),
    }
}

struct PinkNoise {
    rng: u64,
    octaves: [f64; 5],
    counter: u32,
}

impl PinkNoise {
    fn new(seed: u64) -> Self {
        let mut me = Self {
            rng: seed,
            octaves: [0.0; 5],
            counter: 0,
        };
        for slot in 0..5 {
            me.octaves[slot] = me.white();
        }
        me
    }

    fn white(&mut self) -> f64 {
        self.rng = self
            .rng
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.rng >> 33) as f64) / ((1_u64 << 31) as f64) * 2.0 - 1.0
    }

    /// Voss-McCartney 1/f pink noise in [-1.0, 1.0], preserving long-range correlation.
    fn next(&mut self) -> f64 {
        let prev = self.counter;
        self.counter = self.counter.wrapping_add(1);
        let changed = prev ^ self.counter;
        for bit in 0..5 {
            if changed & (1 << bit) != 0 {
                self.octaves[bit] = self.white();
            }
        }
        self.octaves.iter().sum::<f64>() / 5.0
    }
}

struct CdpSession {
    port: u16,
    target_id: String,
    ws: WsClient,
    next_id: u64,
    refs: HashMap<String, i64>,
    console_logs: VecDeque<Value>,
    network_logs: VecDeque<Value>,
    dialogs: VecDeque<Value>,
    block_ads: bool,
    auto_dismiss_dialogs: bool,
    humanize: bool,
    runtime_enabled: bool,
    cursor_x: f64,
    cursor_y: f64,
    pink: PinkNoise,
    child: Option<Child>,
    _profile: Option<TempDir>,
}

impl Drop for CdpSession {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl CdpSession {
    fn open(
        chromium: Option<PathBuf>,
        cdp_url: Option<String>,
        profile_dir: Option<PathBuf>,
        block_ads: bool,
        auto_dismiss_dialogs: bool,
        humanize: bool,
        enable_console: bool,
    ) -> io::Result<Self> {
        let (port, child, profile) = if let Some(url) = cdp_url {
            (parse_cdp_port(&url)?, None, None)
        } else {
            let bin = chromium
                .or_else(|| std::env::var_os("PI_BROWSER_CHROMIUM").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from("chromium"));
            let (user_data_dir, temp_profile) = if let Some(dir) = profile_dir {
                std::fs::create_dir_all(&dir)?;
                (dir, None)
            } else {
                let temp = TempDir::new()?;
                let path = temp.path().to_path_buf();
                (path, Some(temp))
            };
            let mut child = Command::new(&bin)
                .arg("--headless=new")
                .arg("--disable-blink-features=AutomationControlled")
                .arg("--window-size=1440,900")
                .arg("--no-first-run")
                .arg("--no-default-browser-check")
                .arg("--disable-extensions")
                .arg("--disable-component-update")
                .arg("--disable-sync")
                .arg("--no-pings")
                .arg("--disable-background-networking")
                .arg("--remote-debugging-port=0")
                .arg(format!("--user-data-dir={}", user_data_dir.display()))
                .arg("about:blank")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|error| {
                    let hint = if error.kind() == io::ErrorKind::NotFound {
                        " Install chromium on PATH, or set PI_BROWSER_CHROMIUM / cdp_url."
                    } else {
                        ""
                    };
                    io::Error::other(format!(
                        "Failed to launch {}: {error}.{hint}",
                        bin.display()
                    ))
                })?;
            let stderr = child
                .stderr
                .take()
                .ok_or_else(|| io::Error::other("Missing Chromium stderr"))?;
            let port = read_devtools_port(stderr)?;
            (port, Some(child), temp_profile)
        };

        let targets = fetch_targets(port)?;
        let first = targets
            .iter()
            .find(|target| target.get("type").and_then(Value::as_str) == Some("page"))
            .ok_or_else(|| io::Error::other("No page target in /json/list"))?;
        let target_id = first
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let target_path = extract_ws_path(first)?;
        let ws = WsClient::connect(port, &target_path)?;
        let mut session = Self {
            port,
            target_id,
            ws,
            next_id: 1,
            refs: HashMap::new(),
            console_logs: VecDeque::new(),
            network_logs: VecDeque::new(),
            dialogs: VecDeque::new(),
            block_ads,
            auto_dismiss_dialogs,
            humanize,
            runtime_enabled: enable_console,
            cursor_x: 120.0,
            cursor_y: 120.0,
            pink: PinkNoise::new(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0x9e37_79b9_7f4a_7c15),
            ),
            child,
            _profile: profile,
        };
        session.enable_domains()?;
        Ok(session)
    }

    fn enable_domains(&mut self) -> io::Result<()> {
        let _ = self.call("Page.enable", json!({}))?;
        if self.runtime_enabled {
            let _ = self.call("Runtime.enable", json!({}))?;
        }
        let _ = self.call("DOM.enable", json!({}))?;
        let _ = self.call("Network.enable", json!({}))?;
        let _ = self.call("Accessibility.enable", json!({}))?;
        // Strip HeadlessChrome from User-Agent and set a realistic desktop viewport.
        if let Ok(version) = self.call("Browser.getVersion", json!({}))
            && let Some(ua) = version.get("userAgent").and_then(Value::as_str)
        {
            let clean_ua = ua.replace("HeadlessChrome/", "Chrome/");
            let _ = self.call(
                "Network.setUserAgentOverride",
                json!({
                    "userAgent": clean_ua,
                    "acceptLanguage": "en-US,en;q=0.9",
                }),
            );
        }
        let _ = self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": 1440,
                "height": 900,
                "deviceScaleFactor": 1,
                "mobile": false,
            }),
        );
        self.apply_adblock()?;
        Ok(())
    }

    fn next_rand(&mut self) -> f64 {
        (self.pink.next() + 1.0) * 0.5
    }

    fn move_cursor(&mut self, target_x: f64, target_y: f64) -> io::Result<()> {
        if !self.humanize {
            self.cursor_x = target_x;
            self.cursor_y = target_y;
            let _ = self.call(
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": target_x, "y": target_y }),
            )?;
            return Ok(());
        }
        let start_x = self.cursor_x;
        let start_y = self.cursor_y;
        let dx = target_x - start_x;
        let dy = target_y - start_y;
        let distance = (dx * dx + dy * dy).sqrt().max(1.0);
        // Unit perpendicular vector for smooth natural arc + 1/f correlated drift.
        let perp_x = -dy / distance;
        let perp_y = dx / distance;
        let arc = self.pink.next() * (distance * 0.14).min(90.0);
        // Fitts's-Law-like step count scaled logarithmically with distance.
        let steps = (8.0 + (distance / 25.0).ln_1p() * 5.0).clamp(8.0, 26.0) as usize;
        let base_step_ms = 8.0 + (self.pink.next() + 1.0) * 3.0;
        for step in 1..=steps {
            let u = (step as f64) / (steps as f64);
            // Minimum-jerk velocity profile: slow start, peak middle, smooth deceleration.
            let s = u * u * u * (10.0 - 15.0 * u + 6.0 * u * u);
            let envelope = (std::f64::consts::PI * u).sin();
            let drift = (arc + self.pink.next() * 14.0) * envelope;
            let x = start_x + dx * s + perp_x * drift;
            let y = start_y + dy * s + perp_y * drift;
            let _ = self.call(
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": x, "y": y }),
            )?;
            let delay = (base_step_ms + self.pink.next() * 3.5).clamp(4.0, 22.0) as u64;
            std::thread::sleep(Duration::from_millis(delay));
        }
        self.cursor_x = target_x;
        self.cursor_y = target_y;
        Ok(())
    }

    fn apply_adblock(&mut self) -> io::Result<()> {
        let urls: &[&str] = if self.block_ads { BLOCKED_AD_URLS } else { &[] };
        let _ = self.call("Network.setBlockedURLs", json!({ "urls": urls }))?;
        Ok(())
    }

    fn push_bounded(queue: &mut VecDeque<Value>, entry: Value) {
        if queue.len() >= LOG_BUFFER_MAX {
            queue.pop_front();
        }
        queue.push_back(entry);
    }

    fn handle_event(&mut self, message: &Value) {
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return;
        };
        let params = message.get("params").unwrap_or(&Value::Null);
        match method {
            "Runtime.consoleAPICalled" => {
                let level = params.get("type").and_then(Value::as_str).unwrap_or("log");
                let text = params
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|args| {
                        args.iter()
                            .map(|arg| {
                                arg.get("value")
                                    .map(|v| match v.as_str() {
                                        Some(s) => s.to_owned(),
                                        None => v.to_string(),
                                    })
                                    .or_else(|| {
                                        arg.get("description")
                                            .and_then(Value::as_str)
                                            .map(str::to_owned)
                                    })
                                    .unwrap_or_default()
                            })
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                Self::push_bounded(
                    &mut self.console_logs,
                    json!({ "level": level, "text": text }),
                );
            }
            "Runtime.exceptionThrown" => {
                let text = params
                    .pointer("/exceptionDetails/exception/description")
                    .or_else(|| params.pointer("/exceptionDetails/text"))
                    .and_then(Value::as_str)
                    .unwrap_or("Uncaught exception");
                Self::push_bounded(
                    &mut self.console_logs,
                    json!({ "level": "exception", "text": text }),
                );
            }
            "Network.responseReceived" => {
                let response = params.get("response").unwrap_or(&Value::Null);
                Self::push_bounded(
                    &mut self.network_logs,
                    json!({
                        "url": response.get("url").and_then(Value::as_str).unwrap_or(""),
                        "status": response.get("status").and_then(Value::as_u64).unwrap_or(0),
                        "mimeType": response.get("mimeType").and_then(Value::as_str).unwrap_or(""),
                        "type": params.get("type").and_then(Value::as_str).unwrap_or(""),
                    }),
                );
            }
            "Network.loadingFailed" => {
                Self::push_bounded(
                    &mut self.network_logs,
                    json!({
                        "url": params.get("requestId").and_then(Value::as_str).unwrap_or(""),
                        "error": params.get("errorText").and_then(Value::as_str).unwrap_or("failed"),
                        "type": params.get("type").and_then(Value::as_str).unwrap_or(""),
                    }),
                );
            }
            "Page.javascriptDialogOpening" => {
                Self::push_bounded(
                    &mut self.dialogs,
                    json!({
                        "type": params.get("type").and_then(Value::as_str).unwrap_or("alert"),
                        "message": params.get("message").and_then(Value::as_str).unwrap_or(""),
                        "defaultPrompt": params.get("defaultPrompt").and_then(Value::as_str).unwrap_or(""),
                        "auto_dismissed": self.auto_dismiss_dialogs,
                    }),
                );
                if self.auto_dismiss_dialogs {
                    let dismiss_id = self.next_id;
                    self.next_id += 1;
                    if let Ok(payload) = serde_json::to_string(&json!({
                        "id": dismiss_id,
                        "method": "Page.handleJavaScriptDialog",
                        "params": { "accept": false },
                    })) {
                        let _ = self.ws.send_text(&payload);
                    }
                }
            }
            _ => {}
        }
    }

    fn call(&mut self, method: &str, params: Value) -> io::Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = serde_json::to_string(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(io::Error::other)?;
        self.ws.send_text(&payload)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            let raw = self.ws.recv_text()?;
            let message: Value = serde_json::from_str(&raw).map_err(io::Error::other)?;
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = message.get("error") {
                    return Err(io::Error::other(format!("CDP {method}: {error}")));
                }
                return Ok(message.get("result").cloned().unwrap_or(Value::Null));
            }
            self.handle_event(&message);
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("CDP {method} timed out"),
        ))
    }

    fn eval_value(&mut self, expression: &str) -> io::Result<Value> {
        let result = self.call(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true,
            }),
        )?;
        if let Some(exception) = result.get("exceptionDetails") {
            return Err(io::Error::other(format!("JS exception: {exception}")));
        }
        Ok(result
            .get("result")
            .and_then(|value| value.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    fn resolve_target_node(
        &mut self,
        ref_id: Option<&str>,
        selector: Option<&str>,
    ) -> io::Result<Value> {
        if let Some(ref_id) = ref_id {
            let backend_id = self.refs.get(ref_id).copied().ok_or_else(|| {
                io::Error::other(format!("Unknown ref '{ref_id}'. Run snapshot first."))
            })?;
            Ok(json!({ "backendNodeId": backend_id }))
        } else if let Some(selector) = selector {
            let doc = self.call("DOM.getDocument", json!({ "depth": 1 }))?;
            let root_id = doc
                .pointer("/root/nodeId")
                .and_then(Value::as_i64)
                .ok_or_else(|| io::Error::other("Missing document root nodeId"))?;
            let found = self.call(
                "DOM.querySelector",
                json!({ "nodeId": root_id, "selector": selector }),
            )?;
            let node_id = found.get("nodeId").and_then(Value::as_i64).unwrap_or(0);
            if node_id == 0 {
                return Err(io::Error::other(format!("Element not found: {selector}")));
            }
            Ok(json!({ "nodeId": node_id }))
        } else {
            Err(io::Error::other("Provide either ref or selector"))
        }
    }

    fn element_center(&mut self, target: &Value) -> io::Result<(f64, f64)> {
        let _ = self.call("DOM.scrollIntoViewIfNeeded", target.clone());
        let box_model = self.call("DOM.getBoxModel", target.clone())?;
        let quad = box_model
            .pointer("/model/content")
            .and_then(Value::as_array)
            .ok_or_else(|| io::Error::other("Element has no visible box model"))?;
        if quad.len() < 8 {
            return Err(io::Error::other("Invalid box model quad"));
        }
        let coords: Vec<f64> = quad.iter().filter_map(Value::as_f64).collect();
        if coords.len() < 8 {
            return Err(io::Error::other("Invalid box model coordinates"));
        }
        let x = (coords[0] + coords[2] + coords[4] + coords[6]) / 4.0;
        let y = (coords[1] + coords[3] + coords[5] + coords[7]) / 4.0;
        Ok((x, y))
    }

    fn navigate(&mut self, url: &str, wait_ms: u64) -> io::Result<Value> {
        self.refs.clear();
        let nav = self.call("Page.navigate", json!({ "url": url }))?;
        if let Some(error_text) = nav.get("errorText").and_then(Value::as_str) {
            return Err(io::Error::other(format!("Navigation failed: {error_text}")));
        }
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        while Instant::now() < deadline {
            if self
                .eval_value("document.readyState")
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .as_deref()
                == Some("complete")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let info = self.eval_value("({ url: location.href, title: document.title })")?;
        Ok(json!({
            "kind": "navigated",
            "url": info.get("url").and_then(Value::as_str).unwrap_or(url),
            "title": info.get("title").and_then(Value::as_str).unwrap_or(""),
            "dialogs": self.dialogs.iter().cloned().collect::<Vec<_>>(),
        }))
    }

    fn snapshot(&mut self, max_chars: usize) -> io::Result<Value> {
        self.refs.clear();
        let info = self.eval_value(
            r##"(() => {
                const collect = (doc) => {
                    let out = (doc.body?.innerText || "").replace(/\n{3,}/g, "\n\n").trim();
                    for (const frame of doc.querySelectorAll("iframe")) {
                        try {
                            if (frame.contentDocument?.body) {
                                const sub = collect(frame.contentDocument);
                                if (sub) out += "\n\n[iframe " + (frame.src || frame.name || "") + "]\n" + sub;
                            }
                        } catch {}
                    }
                    return out;
                };
                return { url: location.href, title: document.title, body: collect(document) };
            })()"##,
        )?;
        let url = info.get("url").and_then(Value::as_str).unwrap_or("");
        let title = info.get("title").and_then(Value::as_str).unwrap_or("");
        let body = info.get("body").and_then(Value::as_str).unwrap_or("");

        let mut lines = vec![format!("URL: {url}"), format!("Title: {title}")];
        if let Ok(tree) = self.call("Accessibility.getFullAXTree", json!({}))
            && let Some(nodes) = tree.get("nodes").and_then(Value::as_array)
        {
            let mut ref_lines = Vec::new();
            let mut next_ref = 1_usize;
            for node in nodes {
                if node.get("ignored").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let role = node
                    .pointer("/role/value")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let interactive = matches!(
                    role,
                    "button"
                        | "link"
                        | "textbox"
                        | "searchbox"
                        | "combobox"
                        | "checkbox"
                        | "radio"
                        | "menuitem"
                        | "tab"
                        | "option"
                        | "switch"
                        | "slider"
                );
                if !interactive {
                    continue;
                }
                let Some(backend_id) = node.get("backendDOMNodeId").and_then(Value::as_i64) else {
                    continue;
                };
                let name = node
                    .pointer("/name/value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let value = node
                    .pointer("/value/value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let ref_key = format!("e{next_ref}");
                next_ref += 1;
                self.refs.insert(ref_key.clone(), backend_id);
                if value.is_empty() {
                    ref_lines.push(format!("[{ref_key}] {role} \"{name}\""));
                } else {
                    ref_lines.push(format!("[{ref_key}] {role} \"{name}\" value=\"{value}\""));
                }
                if ref_lines.len() >= 150 {
                    break;
                }
            }
            if !ref_lines.is_empty() {
                lines.push("\nInteractive elements (use ref with click/hover/type):".to_owned());
                lines.extend(ref_lines);
            }
        }
        if !self.dialogs.is_empty() {
            lines.push(format!(
                "\nOpen dialogs: {}",
                serde_json::to_string(&self.dialogs).unwrap_or_default()
            ));
        }
        lines.push(format!("\nPage text:\n{body}"));
        let full = lines.join("\n");
        let truncated = full.chars().count() > max_chars;
        let text: String = full.chars().take(max_chars).collect();
        Ok(json!({
            "kind": "snapshot",
            "url": url,
            "title": title,
            "ref_count": self.refs.len(),
            "text": text,
            "truncated": truncated,
        }))
    }

    fn click(&mut self, ref_id: Option<&str>, selector: Option<&str>) -> io::Result<Value> {
        let target = self.resolve_target_node(ref_id, selector)?;
        let (cx, cy) = self.element_center(&target)?;
        let (x, y) = if self.humanize {
            (
                cx + (self.next_rand() - 0.5) * 6.0,
                cy + (self.next_rand() - 0.5) * 6.0,
            )
        } else {
            (cx, cy)
        };
        self.move_cursor(x, y)?;
        let _ = self.call(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
        )?;
        if self.humanize {
            let hold = 35 + (self.next_rand() * 50.0) as u64;
            std::thread::sleep(Duration::from_millis(hold));
        }
        let _ = self.call(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
        )?;
        let info = self.eval_value("({ url: location.href, title: document.title })")?;
        Ok(json!({
            "kind": "clicked",
            "x": x,
            "y": y,
            "url": info.get("url").and_then(Value::as_str).unwrap_or(""),
            "title": info.get("title").and_then(Value::as_str).unwrap_or(""),
        }))
    }

    fn hover(&mut self, ref_id: Option<&str>, selector: Option<&str>) -> io::Result<Value> {
        let target = self.resolve_target_node(ref_id, selector)?;
        let (x, y) = self.element_center(&target)?;
        self.move_cursor(x, y)?;
        Ok(json!({ "kind": "hovered", "x": x, "y": y }))
    }

    fn type_text(
        &mut self,
        ref_id: Option<&str>,
        selector: Option<&str>,
        text: &str,
        submit: bool,
    ) -> io::Result<Value> {
        let target = self.resolve_target_node(ref_id, selector)?;
        let _ = self.call("DOM.scrollIntoViewIfNeeded", target.clone());
        let _ = self.call("DOM.focus", target)?;
        if self.humanize && text.chars().count() <= 200 {
            for ch in text.chars() {
                let mut buf = [0_u8; 4];
                let s = ch.encode_utf8(&mut buf);
                let _ = self.call("Input.insertText", json!({ "text": s }))?;
                // Correlated 1/f typing cadence: fast bursts with natural pauses at word boundaries.
                let tempo = (42.0 + self.pink.next() * 28.0).clamp(18.0, 95.0);
                let boundary_pause = if ch == ' ' || ch == '.' || ch == ',' {
                    35.0 + self.next_rand() * 55.0
                } else {
                    0.0
                };
                std::thread::sleep(Duration::from_millis((tempo + boundary_pause) as u64));
            }
        } else {
            let _ = self.call("Input.insertText", json!({ "text": text }))?;
        }
        if submit {
            let _ = self.press_key("Enter")?;
        }
        Ok(json!({ "kind": "typed", "length": text.len(), "submitted": submit }))
    }

    fn press_key(&mut self, key: &str) -> io::Result<Value> {
        let (code, vk) = match key {
            "Enter" => ("Enter", 13),
            "Escape" => ("Escape", 27),
            "Tab" => ("Tab", 9),
            "Backspace" => ("Backspace", 8),
            "ArrowDown" => ("ArrowDown", 40),
            "ArrowUp" => ("ArrowUp", 38),
            "ArrowLeft" => ("ArrowLeft", 37),
            "ArrowRight" => ("ArrowRight", 39),
            "Space" | " " => ("Space", 32),
            other => (other, 0),
        };
        let _ = self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
            }),
        )?;
        let _ = self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
            }),
        )?;
        Ok(json!({ "kind": "key_pressed", "key": key }))
    }

    fn scroll(&mut self, delta_x: f64, delta_y: f64) -> io::Result<Value> {
        let _ = self.call(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseWheel",
                "x": 100.0,
                "y": 100.0,
                "deltaX": delta_x,
                "deltaY": delta_y,
            }),
        )?;
        Ok(json!({ "kind": "scrolled", "delta_x": delta_x, "delta_y": delta_y }))
    }

    fn wait(
        &mut self,
        selector: Option<&str>,
        text: Option<&str>,
        ms: Option<u64>,
        timeout_ms: u64,
    ) -> io::Result<Value> {
        if let Some(ms) = ms {
            std::thread::sleep(Duration::from_millis(ms.min(30_000)));
            return Ok(json!({ "kind": "waited", "ms": ms.min(30_000) }));
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            if let Some(selector) = selector {
                let encoded = serde_json::to_string(selector).map_err(io::Error::other)?;
                if self
                    .eval_value(&format!("Boolean(document.querySelector({encoded}))"))?
                    .as_bool()
                    == Some(true)
                {
                    return Ok(json!({ "kind": "waited", "selector": selector }));
                }
            } else if let Some(text) = text {
                let encoded = serde_json::to_string(text).map_err(io::Error::other)?;
                if self
                    .eval_value(&format!(
                        "Boolean(document.body && document.body.innerText.includes({encoded}))"
                    ))?
                    .as_bool()
                    == Some(true)
                {
                    return Ok(json!({ "kind": "waited", "text": text }));
                }
            } else {
                return Err(io::Error::other("Provide selector, text, or ms to wait"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Wait condition timed out",
        ))
    }

    fn eval(&mut self, expression: &str) -> io::Result<Value> {
        let value = self.eval_value(expression)?;
        Ok(json!({ "kind": "evaluated", "value": value }))
    }

    fn screenshot(&mut self, full_page: bool) -> io::Result<Value> {
        let result = self.call(
            "Page.captureScreenshot",
            json!({
                "format": "png",
                "captureBeyondViewport": full_page,
            }),
        )?;
        let data = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| io::Error::other("Missing screenshot data"))?;
        Ok(json!({
            "kind": "screenshot",
            "mimeType": "image/png",
            "data": data,
        }))
    }

    fn console(&mut self, clear: bool) -> io::Result<Value> {
        let entries: Vec<Value> = self.console_logs.iter().cloned().collect();
        if clear {
            self.console_logs.clear();
        }
        Ok(json!({ "kind": "console", "entries": entries }))
    }

    fn network(&mut self, clear: bool) -> io::Result<Value> {
        let entries: Vec<Value> = self.network_logs.iter().cloned().collect();
        if clear {
            self.network_logs.clear();
        }
        Ok(json!({ "kind": "network", "entries": entries }))
    }

    fn dialog(&mut self, accept: bool, prompt_text: Option<&str>) -> io::Result<Value> {
        let mut params = json!({ "accept": accept });
        if let Some(text) = prompt_text {
            params["promptText"] = json!(text);
        }
        let _ = self.call("Page.handleJavaScriptDialog", params)?;
        self.dialogs.pop_front();
        Ok(json!({ "kind": "dialog_handled", "accept": accept }))
    }

    fn tabs(&self) -> io::Result<Value> {
        let targets = fetch_targets(self.port)?;
        let tabs: Vec<Value> = targets
            .into_iter()
            .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))
            .map(|t| {
                let id = t.get("id").and_then(Value::as_str).unwrap_or("");
                json!({
                    "id": id,
                    "title": t.get("title").and_then(Value::as_str).unwrap_or(""),
                    "url": t.get("url").and_then(Value::as_str).unwrap_or(""),
                    "active": id == self.target_id,
                })
            })
            .collect();
        Ok(json!({ "kind": "tabs", "tabs": tabs }))
    }

    fn new_tab(&mut self, url: &str) -> io::Result<Value> {
        let created = self.call("Target.createTarget", json!({ "url": url }))?;
        let target_id = created
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| io::Error::other("Missing targetId"))?
            .to_owned();
        self.switch_tab(&target_id)
    }

    fn switch_tab(&mut self, target_id: &str) -> io::Result<Value> {
        let targets = fetch_targets(self.port)?;
        let target = targets
            .iter()
            .find(|t| t.get("id").and_then(Value::as_str) == Some(target_id))
            .ok_or_else(|| io::Error::other(format!("Unknown tab target_id: {target_id}")))?;
        let ws_path = extract_ws_path(target)?;
        self.ws = WsClient::connect(self.port, &ws_path)?;
        self.target_id = target_id.to_owned();
        self.refs.clear();
        self.enable_domains()?;
        Ok(json!({
            "kind": "switched_tab",
            "target_id": target_id,
            "url": target.get("url").and_then(Value::as_str).unwrap_or(""),
            "title": target.get("title").and_then(Value::as_str).unwrap_or(""),
        }))
    }

    fn history(&mut self, delta: i32) -> io::Result<Value> {
        let hist = self.call("Page.getNavigationHistory", json!({}))?;
        let current = hist
            .get("currentIndex")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let entries = hist
            .get("entries")
            .and_then(Value::as_array)
            .ok_or_else(|| io::Error::other("Missing navigation history entries"))?;
        let next_idx = current + i64::from(delta);
        if next_idx < 0 || next_idx as usize >= entries.len() {
            return Err(io::Error::other(
                "No navigation history entry in that direction",
            ));
        }
        let entry_id = entries[next_idx as usize]
            .get("id")
            .and_then(Value::as_i64)
            .ok_or_else(|| io::Error::other("Missing history entry id"))?;
        self.refs.clear();
        let _ = self.call(
            "Page.navigateToHistoryEntry",
            json!({ "entryId": entry_id }),
        )?;
        std::thread::sleep(Duration::from_millis(200));
        let info = self.eval_value("({ url: location.href, title: document.title })")?;
        Ok(json!({
            "kind": if delta < 0 { "back" } else { "forward" },
            "url": info.get("url").and_then(Value::as_str).unwrap_or(""),
            "title": info.get("title").and_then(Value::as_str).unwrap_or(""),
        }))
    }

    fn reload(&mut self, ignore_cache: bool) -> io::Result<Value> {
        self.refs.clear();
        let _ = self.call("Page.reload", json!({ "ignoreCache": ignore_cache }))?;
        std::thread::sleep(Duration::from_millis(200));
        let info = self.eval_value("({ url: location.href, title: document.title })")?;
        Ok(json!({
            "kind": "reloaded",
            "url": info.get("url").and_then(Value::as_str).unwrap_or(""),
            "title": info.get("title").and_then(Value::as_str).unwrap_or(""),
        }))
    }

    fn viewport(&mut self, width: u32, height: u32, mobile: bool) -> io::Result<Value> {
        let w = width.clamp(320, 3840);
        let h = height.clamp(240, 2160);
        let _ = self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": w,
                "height": h,
                "deviceScaleFactor": if mobile { 2 } else { 1 },
                "mobile": mobile,
            }),
        )?;
        Ok(json!({ "kind": "viewport", "width": w, "height": h, "mobile": mobile }))
    }

    fn close_tab(&mut self, target_id: &str) -> io::Result<Value> {
        let _ = self.call("Target.closeTarget", json!({ "targetId": target_id }))?;
        Ok(json!({ "kind": "closed_tab", "target_id": target_id }))
    }

    fn frames(&mut self) -> io::Result<Value> {
        let tree = self.call("Page.getFrameTree", json!({}))?;
        let mut frames = Vec::new();
        fn walk(node: &Value, out: &mut Vec<Value>) {
            if let Some(frame) = node.get("frame") {
                out.push(json!({
                    "id": frame.get("id").and_then(Value::as_str).unwrap_or(""),
                    "parent_id": frame.get("parentId").and_then(Value::as_str),
                    "name": frame.get("name").and_then(Value::as_str).unwrap_or(""),
                    "url": frame.get("url").and_then(Value::as_str).unwrap_or(""),
                }));
            }
            if let Some(children) = node.get("childFrames").and_then(Value::as_array) {
                for child in children {
                    walk(child, out);
                }
            }
        }
        if let Some(root) = tree.get("frameTree") {
            walk(root, &mut frames);
        }
        Ok(json!({ "kind": "frames", "frames": frames }))
    }
}

fn parse_cdp_port(url: &str) -> io::Result<u16> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("ws://"))
        .unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or(rest);
    let port_str = authority
        .rsplit_once(':')
        .map(|(_, port)| port)
        .ok_or_else(|| io::Error::other("Missing port in cdp_url"))?;
    port_str
        .parse::<u16>()
        .map_err(|_| io::Error::other("Invalid port in cdp_url"))
}

fn read_devtools_port(stderr: std::process::ChildStderr) -> io::Result<u16> {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        if let Some(index) = line.find("ws://") {
            let ws_url = line[index..].trim();
            if let Ok(port) = parse_cdp_port(ws_url) {
                return Ok(port);
            }
        }
    }
    Err(io::Error::other(
        "Chromium did not report a DevTools listening port",
    ))
}

fn fetch_targets(port: u16) -> io::Result<Vec<Value>> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(
        stream,
        "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )?;
    stream.flush()?;
    let mut header = Vec::new();
    let mut byte = [0_u8; 1];
    while !header.ends_with(b"\r\n\r\n") {
        if header.len() > 8192 {
            return Err(io::Error::other("DevTools HTTP header too large"));
        }
        stream.read_exact(&mut byte)?;
        header.push(byte[0]);
    }
    let header_text = std::str::from_utf8(&header).map_err(io::Error::other)?;
    let content_length = header_text
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .ok_or_else(|| io::Error::other("Missing Content-Length from /json/list"))?;
    if content_length > 1024 * 1024 {
        return Err(io::Error::other("DevTools /json/list exceeds 1 MiB"));
    }
    let mut body = vec![0_u8; content_length];
    stream.read_exact(&mut body)?;
    let targets: Value = serde_json::from_slice(&body).map_err(io::Error::other)?;
    targets
        .as_array()
        .cloned()
        .ok_or_else(|| io::Error::other("Expected array from /json/list"))
}

fn extract_ws_path(target: &Value) -> io::Result<String> {
    let ws_url = target
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::other("Missing webSocketDebuggerUrl"))?;
    let rest = ws_url
        .strip_prefix("ws://")
        .ok_or_else(|| io::Error::other("Unexpected webSocketDebuggerUrl"))?;
    let path_start = rest
        .find('/')
        .ok_or_else(|| io::Error::other("Missing path in webSocketDebuggerUrl"))?;
    Ok(rest[path_start..].to_owned())
}

struct WsClient {
    stream: TcpStream,
    mask_state: u32,
}

impl WsClient {
    fn connect(port: u16, path: &str) -> io::Result<Self> {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        write!(
            stream,
            "GET {path} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        )?;
        stream.flush()?;
        let mut header = Vec::new();
        let mut byte = [0_u8; 1];
        while !header.ends_with(b"\r\n\r\n") {
            if header.len() > 8192 {
                return Err(io::Error::other("WebSocket upgrade header too large"));
            }
            stream.read_exact(&mut byte)?;
            header.push(byte[0]);
        }
        let status = std::str::from_utf8(&header).unwrap_or("");
        if !status.starts_with("HTTP/1.1 101") {
            return Err(io::Error::other(format!(
                "WebSocket upgrade rejected: {}",
                status.lines().next().unwrap_or("")
            )));
        }
        Ok(Self {
            stream,
            mask_state: 0x1234_5678,
        })
    }

    fn next_mask(&mut self) -> [u8; 4] {
        self.mask_state = self
            .mask_state
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223);
        self.mask_state.to_le_bytes()
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mask = self.next_mask();
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x80 | opcode);
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | len as u8);
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (index, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[index & 3]);
        }
        self.stream.write_all(&frame)?;
        self.stream.flush()
    }

    fn send_text(&mut self, text: &str) -> io::Result<()> {
        self.send_frame(0x1, text.as_bytes())
    }

    fn recv_text(&mut self) -> io::Result<String> {
        let mut message = Vec::new();
        loop {
            let mut head = [0_u8; 2];
            self.stream.read_exact(&mut head)?;
            let fin = head[0] & 0x80 != 0;
            let opcode = head[0] & 0x0f;
            let masked = head[1] & 0x80 != 0;
            let mut len = (head[1] & 0x7f) as u64;
            if len == 126 {
                let mut ext = [0_u8; 2];
                self.stream.read_exact(&mut ext)?;
                len = u16::from_be_bytes(ext) as u64;
            } else if len == 127 {
                let mut ext = [0_u8; 8];
                self.stream.read_exact(&mut ext)?;
                len = u64::from_be_bytes(ext);
            }
            if len as usize > FRAME_BYTES_MAX || message.len() + len as usize > FRAME_BYTES_MAX {
                return Err(io::Error::other("WebSocket frame exceeds 16 MiB"));
            }
            let mask = if masked {
                let mut bytes = [0_u8; 4];
                self.stream.read_exact(&mut bytes)?;
                Some(bytes)
            } else {
                None
            };
            let mut payload = vec![0_u8; len as usize];
            self.stream.read_exact(&mut payload)?;
            if let Some(mask) = mask {
                for (index, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[index & 3];
                }
            }
            match opcode {
                0x8 => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "CDP closed")),
                0x9 => {
                    self.send_frame(0xA, &payload)?;
                    continue;
                }
                0xA => continue,
                0x0 | 0x1 => {
                    message.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(message).map_err(io::Error::other);
                    }
                }
                _ => continue,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[hegel::test]
    fn invalid_browser_requests_keep_their_worker_id(tc: hegel::TestCase) {
        use hegel::generators as gs;

        let id = tc.draw(gs::integers::<u64>().min_value(1));
        let text = tc.draw(gs::text().max_size(64));
        let request = tc.draw(gs::sampled_from(&[
            json!({"operation": "snapshot", "url": text}),
            json!({"operation": "wait", "timeout_ms": text}),
            json!({"operation": format!("unknown_{text}")}),
            json!(text),
        ]));
        let envelope = json!({"id": id, "request": request});
        let reply = reply_to(&mut None, envelope.to_string().as_bytes());
        assert_eq!(reply["id"], id);
        assert_eq!(reply["ok"], false);
        assert!(
            reply["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty())
        );
    }

    #[test]
    fn websocket_frame_round_trip_and_port_parsing() -> io::Result<()> {
        assert_eq!(
            parse_cdp_port("ws://127.0.0.1:9222/devtools/browser/1")?,
            9222
        );
        assert_eq!(parse_cdp_port("http://127.0.0.1:43210")?, 43210);
        assert!(parse_cdp_port("http://127.0.0.1").is_err());

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let server = thread::spawn(move || -> io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            let mut header = Vec::new();
            let mut byte = [0_u8; 1];
            while !header.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte)?;
                header.push(byte[0]);
            }
            stream.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )?;
            let mut head = [0_u8; 2];
            stream.read_exact(&mut head)?;
            let len = (head[1] & 0x7f) as usize;
            let mut mask = [0_u8; 4];
            stream.read_exact(&mut mask)?;
            let mut payload = vec![0_u8; len];
            stream.read_exact(&mut payload)?;
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index & 3];
            }
            let mut reply = vec![0x81, payload.len() as u8];
            reply.extend_from_slice(&payload);
            stream.write_all(&reply)?;
            Ok(())
        });

        let mut client = WsClient::connect(port, "/devtools/page/test")?;
        client.send_text(r#"{"id":1,"method":"Page.enable"}"#)?;
        assert_eq!(client.recv_text()?, r#"{"id":1,"method":"Page.enable"}"#);
        server
            .join()
            .map_err(|_| io::Error::other("server panicked"))??;
        Ok(())
    }
}
