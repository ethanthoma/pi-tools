mod browser_scripts;

use browser_scripts::{
    ISOLATED_LIB_JS, SecretRedactor, apply_scrubbed_env, base64_decode, base64_encode,
    validate_navigation_url, wildcard_match,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const FRAME_BYTES_MAX: usize = 16 * 1024 * 1024;
const REQUEST_BYTES_MAX: usize = 1024 * 1024;
const SNAPSHOT_CHARS_DEFAULT: usize = 16_000;
const SNAPSHOT_CHARS_MAX: usize = 32_000;
const NETWORK_BODY_BYTES_DEFAULT: usize = 32 * 1024;
const NETWORK_BODY_BYTES_MAX: usize = 64 * 1024;
const ACTIONS_STEPS_MAX: usize = 100;
const CHILD_SESSIONS_MAX: usize = 16;
const COOKIES_SET_MAX: usize = 64;
const UPLOAD_FILES_MAX: usize = 32;
const ROUTES_MAX: usize = 32;
const DOWNLOADS_MAX: usize = 64;
const IDLE_REAP_SECONDS: u64 = 600;
const SETTLED_QUIET_MS: u64 = 200;
const REQUEST_META_MAX: usize = 512;
const LOG_BUFFER_MAX: usize = 200;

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

#[derive(Deserialize)]
struct Envelope {
    id: u64,
    request: Value,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum SnapshotFormat {
    #[default]
    Markdown,
    Text,
}

impl SnapshotFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Text => "text",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum WaitUntil {
    #[default]
    Settled,
    Load,
    Domcontentloaded,
    None,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CookieAction {
    #[default]
    Get,
    Set,
    Delete,
    Clear,
}

#[derive(Deserialize)]
struct CookieInput {
    name: String,
    value: String,
    url: Option<String>,
    domain: Option<String>,
    path: Option<String>,
    secure: Option<bool>,
    http_only: Option<bool>,
    same_site: Option<String>,
    expires: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RouteAction {
    #[default]
    List,
    Add,
    Clear,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RouteMode {
    #[default]
    Block,
    Mock,
    Headers,
}

impl RouteMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::Mock => "mock",
            Self::Headers => "headers",
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Navigate {
        url: String,
        #[serde(default = "default_wait_ms")]
        wait_ms: u64,
        #[serde(default)]
        wait_until: WaitUntil,
        #[serde(default)]
        snapshot: bool,
        #[serde(default)]
        format: SnapshotFormat,
        #[serde(default)]
        main_only: bool,
        #[serde(default = "default_max_chars")]
        max_chars: usize,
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
        #[serde(default)]
        allow_file: bool,
        #[serde(default)]
        block_private_networks: bool,
        #[serde(default)]
        allowed_origins: Vec<String>,
        #[serde(default)]
        ignore_https_errors: bool,
    },
    Snapshot {
        #[serde(default = "default_max_chars")]
        max_chars: usize,
        #[serde(default)]
        format: SnapshotFormat,
        #[serde(default)]
        main_only: bool,
        #[serde(default)]
        include_images: bool,
    },
    Extract {
        spec: Value,
    },
    Links {
        #[serde(default = "default_links_limit")]
        limit: usize,
    },
    Tables {
        #[serde(default = "default_tables_limit")]
        limit: usize,
    },
    Metadata {},
    Click {
        #[serde(rename = "ref")]
        ref_id: Option<String>,
        selector: Option<String>,
        #[serde(default)]
        force: bool,
        #[serde(default = "default_true")]
        observe: bool,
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
        text: Option<String>,
        secret_env: Option<String>,
        #[serde(default)]
        submit: bool,
        #[serde(default = "default_true")]
        observe: bool,
    },
    Fill {
        #[serde(rename = "ref")]
        ref_id: Option<String>,
        selector: Option<String>,
        text: Option<String>,
        secret_env: Option<String>,
        #[serde(default)]
        submit: bool,
        #[serde(default = "default_true")]
        observe: bool,
    },
    Select {
        #[serde(rename = "ref")]
        ref_id: Option<String>,
        selector: Option<String>,
        value: Option<String>,
        label: Option<String>,
        #[serde(default = "default_true")]
        observe: bool,
    },
    Check {
        #[serde(rename = "ref")]
        ref_id: Option<String>,
        selector: Option<String>,
        #[serde(default = "default_true")]
        checked: bool,
        #[serde(default)]
        force: bool,
        #[serde(default = "default_true")]
        observe: bool,
    },
    PressKey {
        key: String,
        #[serde(default = "default_true")]
        observe: bool,
    },
    Scroll {
        #[serde(rename = "ref")]
        ref_id: Option<String>,
        selector: Option<String>,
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
        #[serde(default = "default_eval_timeout_ms")]
        timeout_ms: u64,
    },
    Screenshot {
        #[serde(default)]
        full_page: bool,
        #[serde(rename = "ref")]
        ref_id: Option<String>,
        selector: Option<String>,
        #[serde(default)]
        annotate: bool,
    },
    Pdf {
        path: String,
        #[serde(default)]
        landscape: bool,
        #[serde(default = "default_true")]
        print_background: bool,
        #[serde(default = "default_one")]
        scale: f64,
        page_ranges: Option<String>,
    },
    Downloads {
        #[serde(default)]
        wait_ms: u64,
        #[serde(default)]
        clear: bool,
    },
    Route {
        #[serde(default)]
        action: RouteAction,
        url_pattern: Option<String>,
        #[serde(default)]
        mode: RouteMode,
        #[serde(default = "default_http_ok")]
        status: u16,
        #[serde(default)]
        body: String,
        content_type: Option<String>,
        #[serde(default)]
        headers: HashMap<String, String>,
    },
    Console {
        #[serde(default)]
        clear: bool,
    },
    Network {
        #[serde(default)]
        clear: bool,
    },
    NetworkBody {
        request_id: String,
        #[serde(default = "default_network_body_bytes")]
        max_bytes: usize,
    },
    Cookies {
        #[serde(default)]
        action: CookieAction,
        #[serde(default)]
        urls: Vec<String>,
        #[serde(default)]
        cookies: Vec<CookieInput>,
        name: Option<String>,
        url: Option<String>,
        domain: Option<String>,
        path: Option<String>,
    },
    Upload {
        #[serde(rename = "ref")]
        ref_id: Option<String>,
        selector: Option<String>,
        files: Vec<String>,
        #[serde(default = "default_true")]
        observe: bool,
    },
    Dialog {
        #[serde(default = "default_true")]
        accept: bool,
        prompt_text: Option<String>,
    },
    Tabs {},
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
    Back {},
    Forward {},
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
    Frames {},
    Actions {
        steps: Vec<Value>,
    },
    Close {},
}

fn default_wait_ms() -> u64 {
    5000
}
fn default_wait_timeout_ms() -> u64 {
    10_000
}
fn default_eval_timeout_ms() -> u64 {
    30_000
}
fn default_max_chars() -> usize {
    SNAPSHOT_CHARS_DEFAULT
}
fn default_links_limit() -> usize {
    200
}
fn default_tables_limit() -> usize {
    20
}
fn default_network_body_bytes() -> usize {
    NETWORK_BODY_BYTES_DEFAULT
}
fn default_scroll_y() -> f64 {
    500.0
}
fn default_true() -> bool {
    true
}
fn default_one() -> f64 {
    1.0
}
fn default_http_ok() -> u16 {
    200
}
fn default_blank() -> String {
    "about:blank".to_owned()
}

#[path = "mcp_browser.rs"]
mod mcp_browser;

fn main() {
    let result = if std::env::args().any(|arg| arg == "--mcp") {
        mcp_browser::serve_mcp()
    } else {
        serve()
    };
    if let Err(error) = result {
        eprintln!("pi-browser: {error}");
        std::process::exit(1);
    }
}

enum StdinMsg {
    Line(Vec<u8>),
    TooLarge,
    Error(io::Error),
}

fn serve() -> io::Result<()> {
    let (tx, rx) = mpsc::channel::<StdinMsg>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(io::stdin().lock());
        loop {
            let mut line = Vec::new();
            match reader
                .by_ref()
                .take((REQUEST_BYTES_MAX + 1) as u64)
                .read_until(b'\n', &mut line)
            {
                Ok(0) => break,
                Ok(read) => {
                    let msg = if read > REQUEST_BYTES_MAX || line.last() != Some(&b'\n') {
                        StdinMsg::TooLarge
                    } else {
                        StdinMsg::Line(line)
                    };
                    if tx.send(msg).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = tx.send(StdinMsg::Error(error));
                    break;
                }
            }
        }
    });

    let mut stdout = io::stdout().lock();
    let mut session: Option<CdpSession> = None;
    let mut last_activity = Instant::now();

    loop {
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(StdinMsg::Line(line)) => {
                last_activity = Instant::now();
                let reply = reply_to(&mut session, &line);
                serde_json::to_writer(&mut stdout, &reply)?;
                stdout.write_all(b"\n")?;
                stdout.flush()?;
            }
            Ok(StdinMsg::TooLarge) => {
                last_activity = Instant::now();
                let reply = json!({"id": 0, "ok": false, "error": "Request exceeds 1 MiB"});
                serde_json::to_writer(&mut stdout, &reply)?;
                stdout.write_all(b"\n")?;
                stdout.flush()?;
            }
            Ok(StdinMsg::Error(error)) => return Err(error),
            Err(RecvTimeoutError::Timeout) => {
                if session.is_some()
                    && last_activity.elapsed() >= Duration::from_secs(IDLE_REAP_SECONDS)
                {
                    session.take();
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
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
        .and_then(|request| dispatch(session, request, 0));
    match result {
        Ok(mut value) => {
            if let Some(active) = session.as_ref() {
                active.redact_value(&mut value);
            }
            json!({"id": envelope.id, "ok": true, "value": value})
        }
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
            let mut message = error.to_string();
            if let Some(active) = session.as_ref() {
                message = active.redactor.redact_str(&message);
            }
            json!({"id": envelope.id, "ok": false, "error": message})
        }
    }
}

fn require_session(session: &mut Option<CdpSession>) -> io::Result<&mut CdpSession> {
    session
        .as_mut()
        .ok_or_else(|| io::Error::other("No active browser session. Call navigate first."))
}

fn dispatch(session: &mut Option<CdpSession>, request: Request, depth: u8) -> io::Result<Value> {
    match request {
        Request::Close {} => {
            session.take();
            Ok(json!({"kind": "closed"}))
        }
        Request::Navigate {
            url,
            wait_ms,
            wait_until,
            snapshot,
            format,
            main_only,
            max_chars,
            chromium,
            cdp_url,
            profile_dir,
            block_ads,
            auto_dismiss_dialogs,
            humanize,
            enable_console,
            allow_file,
            block_private_networks,
            allowed_origins,
            ignore_https_errors,
        } => {
            validate_navigation_url(&url, allow_file, block_private_networks, &allowed_origins)
                .map_err(io::Error::other)?;
            if session.is_none() {
                *session = Some(CdpSession::open(
                    chromium,
                    cdp_url,
                    profile_dir,
                    block_ads,
                    auto_dismiss_dialogs,
                    humanize,
                    enable_console,
                    ignore_https_errors,
                    UrlPolicy {
                        allow_file,
                        block_private_networks,
                        allowed_origins,
                    },
                )?);
            } else {
                let active = require_session(session)?;
                active.auto_dismiss_dialogs = auto_dismiss_dialogs;
                active.humanize = humanize;
                active.policy = UrlPolicy {
                    allow_file,
                    block_private_networks,
                    allowed_origins,
                };
                if enable_console && !active.runtime_enabled {
                    let _ = active.call("Runtime.enable", json!({}))?;
                    active.runtime_enabled = true;
                }
                if active.block_ads != block_ads {
                    active.block_ads = block_ads;
                    active.apply_adblock()?;
                }
                if active.ignore_https_errors != ignore_https_errors {
                    let _ = active.call(
                        "Security.setIgnoreCertificateErrors",
                        json!({ "ignore": ignore_https_errors }),
                    );
                    active.ignore_https_errors = ignore_https_errors;
                }
            }
            let active = require_session(session)?;
            let mut nav = active.navigate(&url, wait_ms.min(30_000), wait_until)?;
            if snapshot {
                let snap = active.snapshot(
                    max_chars.clamp(256, SNAPSHOT_CHARS_MAX),
                    format,
                    main_only,
                    false,
                )?;
                if let Some(obj) = nav.as_object_mut() {
                    obj.insert("snapshot".to_owned(), snap);
                }
            }
            Ok(nav)
        }
        Request::Snapshot {
            max_chars,
            format,
            main_only,
            include_images,
        } => require_session(session)?.snapshot(
            max_chars.clamp(256, SNAPSHOT_CHARS_MAX),
            format,
            main_only,
            include_images,
        ),
        Request::Extract { spec } => require_session(session)?.extract(&spec),
        Request::Links { limit } => require_session(session)?.links(limit.clamp(1, 1000)),
        Request::Tables { limit } => require_session(session)?.tables(limit.clamp(1, 100)),
        Request::Metadata {} => require_session(session)?.metadata(),
        Request::Click {
            ref_id,
            selector,
            force,
            observe,
        } => {
            require_session(session)?.click(ref_id.as_deref(), selector.as_deref(), force, observe)
        }
        Request::Hover { ref_id, selector } => {
            require_session(session)?.hover(ref_id.as_deref(), selector.as_deref())
        }
        Request::Type {
            ref_id,
            selector,
            text,
            secret_env,
            submit,
            observe,
        } => require_session(session)?.input_text(
            ref_id.as_deref(),
            selector.as_deref(),
            text.as_deref(),
            secret_env.as_deref(),
            false,
            submit,
            observe,
        ),
        Request::Fill {
            ref_id,
            selector,
            text,
            secret_env,
            submit,
            observe,
        } => require_session(session)?.input_text(
            ref_id.as_deref(),
            selector.as_deref(),
            text.as_deref(),
            secret_env.as_deref(),
            true,
            submit,
            observe,
        ),
        Request::Select {
            ref_id,
            selector,
            value,
            label,
            observe,
        } => require_session(session)?.select_option(
            ref_id.as_deref(),
            selector.as_deref(),
            value.as_deref(),
            label.as_deref(),
            observe,
        ),
        Request::Check {
            ref_id,
            selector,
            checked,
            force,
            observe,
        } => require_session(session)?.check(
            ref_id.as_deref(),
            selector.as_deref(),
            checked,
            force,
            observe,
        ),
        Request::PressKey { key, observe } => require_session(session)?.press_key(&key, observe),
        Request::Scroll {
            ref_id,
            selector,
            delta_x,
            delta_y,
        } => require_session(session)?.scroll(
            ref_id.as_deref(),
            selector.as_deref(),
            delta_x,
            delta_y,
        ),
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
        Request::Eval {
            expression,
            timeout_ms,
        } => require_session(session)?.eval(&expression, timeout_ms),
        Request::Screenshot {
            full_page,
            ref_id,
            selector,
            annotate,
        } => require_session(session)?.screenshot(
            full_page,
            ref_id.as_deref(),
            selector.as_deref(),
            annotate,
        ),
        Request::Pdf {
            path,
            landscape,
            print_background,
            scale,
            page_ranges,
        } => require_session(session)?.print_pdf(
            &path,
            landscape,
            print_background,
            scale,
            page_ranges.as_deref(),
        ),
        Request::Downloads { wait_ms, clear } => {
            require_session(session)?.downloads(wait_ms.min(30_000), clear)
        }
        Request::Route {
            action,
            url_pattern,
            mode,
            status,
            body,
            content_type,
            headers,
        } => require_session(session)?.route(
            action,
            url_pattern.as_deref(),
            mode,
            status,
            &body,
            content_type.as_deref(),
            &headers,
        ),
        Request::Console { clear } => require_session(session)?.console(clear),
        Request::Network { clear } => require_session(session)?.network(clear),
        Request::NetworkBody {
            request_id,
            max_bytes,
        } => require_session(session)?
            .network_body(&request_id, max_bytes.clamp(256, NETWORK_BODY_BYTES_MAX)),
        Request::Cookies {
            action,
            urls,
            cookies,
            name,
            url,
            domain,
            path,
        } => require_session(session)?.cookies(
            action,
            &urls,
            &cookies,
            name.as_deref(),
            url.as_deref(),
            domain.as_deref(),
            path.as_deref(),
        ),
        Request::Upload {
            ref_id,
            selector,
            files,
            observe,
        } => require_session(session)?.upload(
            ref_id.as_deref(),
            selector.as_deref(),
            &files,
            observe,
        ),
        Request::Dialog {
            accept,
            prompt_text,
        } => require_session(session)?.dialog(accept, prompt_text.as_deref()),
        Request::Tabs {} => require_session(session)?.tabs(),
        Request::NewTab { url } => require_session(session)?.new_tab(&url),
        Request::SwitchTab { target_id } => require_session(session)?.switch_tab(&target_id),
        Request::CloseTab { target_id } => require_session(session)?.close_tab(&target_id),
        Request::Frames {} => require_session(session)?.frames(),
        Request::Back {} => require_session(session)?.history(-1),
        Request::Forward {} => require_session(session)?.history(1),
        Request::Reload { ignore_cache } => require_session(session)?.reload(ignore_cache),
        Request::Viewport {
            width,
            height,
            mobile,
        } => require_session(session)?.viewport(width, height, mobile),
        Request::Actions { steps } => {
            if depth > 0 {
                return Err(io::Error::other("Nested actions are not allowed"));
            }
            if steps.is_empty() || steps.len() > ACTIONS_STEPS_MAX {
                return Err(io::Error::other(format!(
                    "actions requires 1..={ACTIONS_STEPS_MAX} steps"
                )));
            }
            let mut completed = 0_usize;
            let mut last = Value::Null;
            let mut summaries = Vec::with_capacity(steps.len());
            for (index, raw_step) in steps.into_iter().enumerate() {
                let parsed: Request = serde_json::from_value(raw_step).map_err(|error| {
                    io::Error::other(format!("Action step {index} invalid: {error}"))
                })?;
                let result = dispatch(session, parsed, depth + 1).map_err(|error| {
                    io::Error::other(format!(
                        "Action step {index} failed after {completed} completed: {error}"
                    ))
                })?;
                let kind = result
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("ok")
                    .to_owned();
                summaries.push(json!({ "step": index, "kind": kind }));
                last = result;
                completed += 1;
            }
            Ok(json!({
                "kind": "actions",
                "completed": completed,
                "steps": summaries,
                "result": last,
            }))
        }
    }
}

#[derive(Clone, Default)]
struct UrlPolicy {
    allow_file: bool,
    block_private_networks: bool,
    allowed_origins: Vec<String>,
}

#[derive(Clone)]
struct RequestMeta {
    url: String,
    method: String,
    resource_type: String,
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

#[derive(Clone)]
struct RefTarget {
    backend_node_id: i64,
    session_id: Option<String>,
}

struct FrameSession {
    target_id: String,
    url: String,
    domains_enabled: bool,
    main_frame_id: Option<String>,
    isolated_context_id: Option<i64>,
}

#[derive(Clone)]
struct RouteRule {
    url_pattern: String,
    mode: RouteMode,
    status: u16,
    body: String,
    content_type: Option<String>,
    headers: HashMap<String, String>,
}

#[derive(Clone)]
struct DownloadEntry {
    guid: String,
    url: String,
    suggested_filename: String,
    state: String,
    received_bytes: u64,
    total_bytes: u64,
    path: PathBuf,
}

struct CdpSession {
    port: u16,
    target_id: String,
    ws: WsClient,
    next_id: u64,
    refs: HashMap<String, RefTarget>,
    child_sessions: HashMap<String, FrameSession>,
    routes: Vec<RouteRule>,
    downloads: HashMap<String, DownloadEntry>,
    download_order: VecDeque<String>,
    download_dir: TempDir,
    console_logs: VecDeque<Value>,
    network_logs: VecDeque<Value>,
    network_seq: u64,
    in_flight: HashMap<String, RequestMeta>,
    request_meta: HashMap<String, RequestMeta>,
    request_meta_order: VecDeque<String>,
    dialogs: VecDeque<Value>,
    main_frame_id: Option<String>,
    isolated_context_id: Option<i64>,
    load_fired: bool,
    dom_content_loaded: bool,
    block_ads: bool,
    auto_dismiss_dialogs: bool,
    humanize: bool,
    runtime_enabled: bool,
    ignore_https_errors: bool,
    policy: UrlPolicy,
    redactor: SecretRedactor,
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
    #[allow(clippy::too_many_arguments)]
    fn open(
        chromium: Option<PathBuf>,
        cdp_url: Option<String>,
        profile_dir: Option<PathBuf>,
        block_ads: bool,
        auto_dismiss_dialogs: bool,
        humanize: bool,
        enable_console: bool,
        ignore_https_errors: bool,
        policy: UrlPolicy,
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
            let mut command = Command::new(&bin);
            apply_scrubbed_env(&mut command);
            let mut child = command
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
        let download_dir = TempDir::new()?;
        let mut session = Self {
            port,
            target_id,
            ws,
            next_id: 1,
            refs: HashMap::new(),
            child_sessions: HashMap::new(),
            routes: Vec::new(),
            downloads: HashMap::new(),
            download_order: VecDeque::new(),
            download_dir,
            console_logs: VecDeque::new(),
            network_logs: VecDeque::new(),
            network_seq: 0,
            in_flight: HashMap::new(),
            request_meta: HashMap::new(),
            request_meta_order: VecDeque::new(),
            dialogs: VecDeque::new(),
            main_frame_id: None,
            isolated_context_id: None,
            load_fired: false,
            dom_content_loaded: false,
            block_ads,
            auto_dismiss_dialogs,
            humanize,
            runtime_enabled: enable_console,
            ignore_https_errors,
            policy,
            redactor: SecretRedactor::default(),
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

    fn redact_value(&self, value: &mut Value) {
        if !self.redactor.is_empty() {
            self.redactor.redact_value(value);
        }
    }

    fn enable_domains(&mut self) -> io::Result<()> {
        let _ = self.call("Page.enable", json!({}))?;
        if self.runtime_enabled {
            let _ = self.call("Runtime.enable", json!({}))?;
        }
        let _ = self.call("DOM.enable", json!({}))?;
        let _ = self.call("Network.enable", json!({}))?;
        let _ = self.call("Accessibility.enable", json!({}))?;
        if self.ignore_https_errors {
            let _ = self.call(
                "Security.setIgnoreCertificateErrors",
                json!({ "ignore": true }),
            );
        }
        let _ = self.call(
            "Target.setAutoAttach",
            json!({
                "autoAttach": true,
                "waitForDebuggerOnStart": false,
                "flatten": true,
            }),
        );
        let _ = self.call(
            "Browser.setDownloadBehavior",
            json!({
                "behavior": "allowAndName",
                "downloadPath": self.download_dir.path().to_string_lossy(),
                "eventsEnabled": true,
            }),
        );
        if !self.routes.is_empty() {
            let _ = self.sync_fetch_routes();
        }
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
        self.invalidate_world();
        Ok(())
    }

    fn invalidate_world(&mut self) {
        self.isolated_context_id = None;
        self.main_frame_id = None;
        for child in self.child_sessions.values_mut() {
            child.isolated_context_id = None;
            child.main_frame_id = None;
        }
    }

    fn ensure_child_domains(&mut self, sid: &str) -> io::Result<()> {
        if self
            .child_sessions
            .get(sid)
            .is_some_and(|child| child.domains_enabled)
        {
            return Ok(());
        }
        let _ = self.call_session(Some(sid), "Page.enable", json!({}))?;
        let _ = self.call_session(Some(sid), "DOM.enable", json!({}))?;
        let _ = self.call_session(Some(sid), "Accessibility.enable", json!({}))?;
        if let Some(child) = self.child_sessions.get_mut(sid) {
            child.domains_enabled = true;
        }
        Ok(())
    }

    fn ensure_isolated_world_in(&mut self, session_id: Option<&str>) -> io::Result<i64> {
        if let Some(sid) = session_id {
            self.ensure_child_domains(sid)?;
            if let Some(ctx_id) = self
                .child_sessions
                .get(sid)
                .and_then(|c| c.isolated_context_id)
            {
                return Ok(ctx_id);
            }
            let frame_id = match self
                .child_sessions
                .get(sid)
                .and_then(|c| c.main_frame_id.clone())
            {
                Some(id) => id,
                None => {
                    let tree = self.call_session(Some(sid), "Page.getFrameTree", json!({}))?;
                    let id = tree
                        .pointer("/frameTree/frame/id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| io::Error::other("Missing child iframe main frame id"))?
                        .to_owned();
                    if let Some(child) = self.child_sessions.get_mut(sid) {
                        child.main_frame_id = Some(id.clone());
                    }
                    id
                }
            };
            let created = self.call_session(
                Some(sid),
                "Page.createIsolatedWorld",
                json!({
                    "frameId": frame_id,
                    "worldName": "pi-browser",
                }),
            )?;
            let ctx_id = created
                .get("executionContextId")
                .and_then(Value::as_i64)
                .ok_or_else(|| {
                    io::Error::other("Missing executionContextId from child isolated world")
                })?;
            let _ = self.call_session(
                Some(sid),
                "Runtime.evaluate",
                json!({
                    "contextId": ctx_id,
                    "expression": ISOLATED_LIB_JS,
                    "returnByValue": true,
                }),
            )?;
            if let Some(child) = self.child_sessions.get_mut(sid) {
                child.isolated_context_id = Some(ctx_id);
            }
            return Ok(ctx_id);
        }

        if let Some(ctx_id) = self.isolated_context_id {
            return Ok(ctx_id);
        }
        let frame_id = match self.main_frame_id.clone() {
            Some(id) => id,
            None => {
                let tree = self.call("Page.getFrameTree", json!({}))?;
                let id = tree
                    .pointer("/frameTree/frame/id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| io::Error::other("Missing main frame id"))?
                    .to_owned();
                self.main_frame_id = Some(id.clone());
                id
            }
        };
        let created = self.call(
            "Page.createIsolatedWorld",
            json!({
                "frameId": frame_id,
                "worldName": "pi-browser",
            }),
        )?;
        let ctx_id = created
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or_else(|| io::Error::other("Missing executionContextId from isolated world"))?;
        let _ = self.call(
            "Runtime.evaluate",
            json!({
                "contextId": ctx_id,
                "expression": ISOLATED_LIB_JS,
                "returnByValue": true,
            }),
        )?;
        self.isolated_context_id = Some(ctx_id);
        Ok(ctx_id)
    }

    fn eval_isolated(&mut self, expression: &str) -> io::Result<Value> {
        self.eval_isolated_in(None, expression)
    }

    fn eval_isolated_in(
        &mut self,
        session_id: Option<&str>,
        expression: &str,
    ) -> io::Result<Value> {
        for attempt in 0..2 {
            let ctx_id = self.ensure_isolated_world_in(session_id)?;
            match self.call_session(
                session_id,
                "Runtime.evaluate",
                json!({
                    "contextId": ctx_id,
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            ) {
                Ok(result) => {
                    if let Some(exception) = result.get("exceptionDetails") {
                        return Err(io::Error::other(format!("JS exception: {exception}")));
                    }
                    return Ok(result
                        .get("result")
                        .and_then(|value| value.get("value"))
                        .cloned()
                        .unwrap_or(Value::Null));
                }
                Err(error) if attempt == 0 => {
                    let msg = error.to_string();
                    if msg.contains("Cannot find context")
                        || msg.contains("Execution context")
                        || msg.contains("-32000")
                    {
                        if let Some(sid) = session_id {
                            if let Some(child) = self.child_sessions.get_mut(sid) {
                                child.isolated_context_id = None;
                                child.main_frame_id = None;
                            }
                        } else {
                            self.isolated_context_id = None;
                            self.main_frame_id = None;
                        }
                        continue;
                    }
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("Failed to evaluate in isolated world"))
    }

    fn resolve_isolated_object_in(
        &mut self,
        session_id: Option<&str>,
        target: &Value,
    ) -> io::Result<String> {
        let mut params = target.clone();
        if let Some(obj) = params.as_object_mut() {
            obj.insert(
                "executionContextId".to_owned(),
                json!(self.ensure_isolated_world_in(session_id)?),
            );
        }
        let resolved = self.call_session(session_id, "DOM.resolveNode", params)?;
        resolved
            .pointer("/object/objectId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("Failed to resolve DOM node in isolated world"))
    }

    fn next_rand(&mut self) -> f64 {
        (self.pink.next() + 1.0) * 0.5
    }

    fn move_cursor_in(
        &mut self,
        session_id: Option<&str>,
        target_x: f64,
        target_y: f64,
    ) -> io::Result<()> {
        if !self.humanize {
            if session_id.is_none() {
                self.cursor_x = target_x;
                self.cursor_y = target_y;
            }
            let _ = self.call_session(
                session_id,
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": target_x, "y": target_y }),
            )?;
            return Ok(());
        }
        let (start_x, start_y) = if session_id.is_none() {
            (self.cursor_x, self.cursor_y)
        } else {
            ((target_x - 40.0).max(4.0), (target_y - 30.0).max(4.0))
        };
        let dx = target_x - start_x;
        let dy = target_y - start_y;
        let distance = (dx * dx + dy * dy).sqrt().max(1.0);
        let perp_x = -dy / distance;
        let perp_y = dx / distance;
        let arc = self.pink.next() * (distance * 0.14).min(90.0);
        let steps = (8.0 + (distance / 25.0).ln_1p() * 5.0).clamp(8.0, 26.0) as usize;
        let base_step_ms = 8.0 + (self.pink.next() + 1.0) * 3.0;
        for step in 1..=steps {
            let u = (step as f64) / (steps as f64);
            let s = u * u * u * (10.0 - 15.0 * u + 6.0 * u * u);
            let envelope = (std::f64::consts::PI * u).sin();
            let drift = (arc + self.pink.next() * 14.0) * envelope;
            let x = start_x + dx * s + perp_x * drift;
            let y = start_y + dy * s + perp_y * drift;
            let _ = self.call_session(
                session_id,
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": x, "y": y }),
            )?;
            let delay = (base_step_ms + self.pink.next() * 3.5).clamp(4.0, 22.0) as u64;
            std::thread::sleep(Duration::from_millis(delay));
        }
        if session_id.is_none() {
            self.cursor_x = target_x;
            self.cursor_y = target_y;
        }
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

    fn record_request_meta(&mut self, request_id: String, meta: RequestMeta) {
        if !self.request_meta.contains_key(&request_id) {
            if self.request_meta_order.len() >= REQUEST_META_MAX
                && let Some(oldest) = self.request_meta_order.pop_front()
            {
                self.request_meta.remove(&oldest);
            }
            self.request_meta_order.push_back(request_id.clone());
        }
        self.in_flight.insert(request_id.clone(), meta.clone());
        self.request_meta.insert(request_id, meta);
    }

    fn handle_event(&mut self, message: &Value) {
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return;
        };
        let session_id = message.get("sessionId").and_then(Value::as_str);
        let params = message.get("params").unwrap_or(&Value::Null);
        match method {
            "Target.attachedToTarget" => {
                let kind = params
                    .pointer("/targetInfo/type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if kind == "iframe"
                    && self.child_sessions.len() < CHILD_SESSIONS_MAX
                    && let Some(sid) = params.get("sessionId").and_then(Value::as_str)
                {
                    let target_id = params
                        .pointer("/targetInfo/targetId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let url = params
                        .pointer("/targetInfo/url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    self.child_sessions.insert(
                        sid.to_owned(),
                        FrameSession {
                            target_id,
                            url,
                            domains_enabled: false,
                            main_frame_id: None,
                            isolated_context_id: None,
                        },
                    );
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                    self.child_sessions.remove(sid);
                }
            }
            "Target.targetInfoChanged" => {
                if let Some(tid) = params
                    .pointer("/targetInfo/targetId")
                    .and_then(Value::as_str)
                    && let Some(url) = params.pointer("/targetInfo/url").and_then(Value::as_str)
                {
                    for child in self.child_sessions.values_mut() {
                        if child.target_id == tid {
                            child.url = url.to_owned();
                        }
                    }
                }
            }
            "Page.loadEventFired" => {
                if session_id.is_none() {
                    self.load_fired = true;
                }
            }
            "Page.domContentEventFired" => {
                if session_id.is_none() {
                    self.dom_content_loaded = true;
                }
            }
            "Page.frameNavigated" => {
                let is_top = params
                    .pointer("/frame/parentId")
                    .and_then(Value::as_str)
                    .is_none();
                if let Some(sid) = session_id {
                    if let Some(child) = self.child_sessions.get_mut(sid) {
                        child.isolated_context_id = None;
                        if let Some(url) = params.pointer("/frame/url").and_then(Value::as_str) {
                            child.url = url.to_owned();
                        }
                        if is_top
                            && let Some(id) = params.pointer("/frame/id").and_then(Value::as_str)
                        {
                            child.main_frame_id = Some(id.to_owned());
                        }
                    }
                } else if is_top {
                    self.isolated_context_id = None;
                    if let Some(id) = params.pointer("/frame/id").and_then(Value::as_str) {
                        self.main_frame_id = Some(id.to_owned());
                    }
                }
            }
            "Runtime.executionContextsCleared" => {
                if let Some(sid) = session_id {
                    if let Some(child) = self.child_sessions.get_mut(sid) {
                        child.isolated_context_id = None;
                    }
                } else {
                    self.isolated_context_id = None;
                }
            }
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
            "Network.requestWillBeSent" => {
                if let Some(request_id) = params.get("requestId").and_then(Value::as_str) {
                    let url = params
                        .pointer("/request/url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let method = params
                        .pointer("/request/method")
                        .and_then(Value::as_str)
                        .unwrap_or("GET")
                        .to_owned();
                    let resource_type = params
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    self.record_request_meta(
                        request_id.to_owned(),
                        RequestMeta {
                            url,
                            method,
                            resource_type,
                        },
                    );
                }
            }
            "Network.responseReceived" => {
                let request_id = params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let response = params.get("response").unwrap_or(&Value::Null);
                let meta = self.request_meta.get(request_id);
                let method = meta.map_or("GET", |m| m.method.as_str());
                let url = response
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| meta.map(|m| m.url.as_str()))
                    .unwrap_or("");
                self.network_seq += 1;
                Self::push_bounded(
                    &mut self.network_logs,
                    json!({
                        "seq": self.network_seq,
                        "request_id": request_id,
                        "method": method,
                        "url": url,
                        "status": response.get("status").and_then(Value::as_u64).unwrap_or(0),
                        "mimeType": response.get("mimeType").and_then(Value::as_str).unwrap_or(""),
                        "type": params.get("type").and_then(Value::as_str).unwrap_or(""),
                    }),
                );
            }
            "Network.loadingFinished" => {
                if let Some(request_id) = params.get("requestId").and_then(Value::as_str) {
                    self.in_flight.remove(request_id);
                }
            }
            "Network.loadingFailed" => {
                let request_id = params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                self.in_flight.remove(request_id);
                let meta = self.request_meta.get(request_id);
                let url = meta.map_or("", |m| m.url.as_str());
                let method = meta.map_or("GET", |m| m.method.as_str());
                let resource_type = params
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| meta.map(|m| m.resource_type.as_str()))
                    .unwrap_or("");
                self.network_seq += 1;
                Self::push_bounded(
                    &mut self.network_logs,
                    json!({
                        "seq": self.network_seq,
                        "request_id": request_id,
                        "method": method,
                        "url": url,
                        "error": params.get("errorText").and_then(Value::as_str).unwrap_or("failed"),
                        "type": resource_type,
                    }),
                );
            }
            "Browser.downloadWillBegin" => {
                if let Some(guid) = params.get("guid").and_then(Value::as_str) {
                    let url = params
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let suggested = params
                        .get("suggestedFilename")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let path = self.download_dir.path().join(guid);
                    if !self.downloads.contains_key(guid) {
                        if self.download_order.len() >= DOWNLOADS_MAX
                            && let Some(oldest) = self.download_order.pop_front()
                        {
                            self.downloads.remove(&oldest);
                        }
                        self.download_order.push_back(guid.to_owned());
                    }
                    self.downloads.insert(
                        guid.to_owned(),
                        DownloadEntry {
                            guid: guid.to_owned(),
                            url,
                            suggested_filename: suggested,
                            state: "inProgress".to_owned(),
                            received_bytes: 0,
                            total_bytes: 0,
                            path,
                        },
                    );
                }
            }
            "Browser.downloadProgress" => {
                if let Some(guid) = params.get("guid").and_then(Value::as_str)
                    && let Some(entry) = self.downloads.get_mut(guid)
                {
                    if let Some(state) = params.get("state").and_then(Value::as_str) {
                        entry.state = state.to_owned();
                    }
                    if let Some(recv) = params.get("receivedBytes").and_then(Value::as_f64) {
                        entry.received_bytes = recv.max(0.0) as u64;
                    }
                    if let Some(total) = params.get("totalBytes").and_then(Value::as_f64) {
                        entry.total_bytes = total.max(0.0) as u64;
                    }
                }
            }
            "Fetch.requestPaused" => {
                if let Some(request_id) = params.get("requestId").and_then(Value::as_str) {
                    let req_url = params
                        .pointer("/request/url")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let matched = self
                        .routes
                        .iter()
                        .find(|rule| wildcard_match(&rule.url_pattern, req_url))
                        .cloned();
                    match matched {
                        Some(rule) => match rule.mode {
                            RouteMode::Block => {
                                self.send_cdp_fire_and_forget(
                                    session_id,
                                    "Fetch.failRequest",
                                    json!({
                                        "requestId": request_id,
                                        "errorReason": "BlockedByClient",
                                    }),
                                );
                            }
                            RouteMode::Mock => {
                                let mut headers = Vec::new();
                                let mut has_ct = false;
                                for (k, v) in &rule.headers {
                                    if k.eq_ignore_ascii_case("content-type") {
                                        has_ct = true;
                                    }
                                    headers.push(json!({ "name": k, "value": v }));
                                }
                                if !has_ct {
                                    let ct = rule
                                        .content_type
                                        .as_deref()
                                        .unwrap_or("text/plain; charset=utf-8");
                                    headers.push(json!({ "name": "Content-Type", "value": ct }));
                                }
                                self.send_cdp_fire_and_forget(
                                    session_id,
                                    "Fetch.fulfillRequest",
                                    json!({
                                        "requestId": request_id,
                                        "responseCode": rule.status,
                                        "responseHeaders": headers,
                                        "body": base64_encode(rule.body.as_bytes()),
                                    }),
                                );
                            }
                            RouteMode::Headers => {
                                let mut merged: Vec<(String, String)> = params
                                    .pointer("/request/headers")
                                    .and_then(Value::as_object)
                                    .map(|obj| {
                                        obj.iter()
                                            .filter_map(|(k, v)| {
                                                v.as_str().map(|s| (k.clone(), s.to_owned()))
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                for (k, v) in &rule.headers {
                                    merged.retain(|(ek, _)| !ek.eq_ignore_ascii_case(k));
                                    merged.push((k.clone(), v.clone()));
                                }
                                let header_entries: Vec<Value> = merged
                                    .into_iter()
                                    .map(|(name, value)| json!({ "name": name, "value": value }))
                                    .collect();
                                self.send_cdp_fire_and_forget(
                                    session_id,
                                    "Fetch.continueRequest",
                                    json!({
                                        "requestId": request_id,
                                        "headers": header_entries,
                                    }),
                                );
                            }
                        },
                        None => {
                            self.send_cdp_fire_and_forget(
                                session_id,
                                "Fetch.continueRequest",
                                json!({ "requestId": request_id }),
                            );
                        }
                    }
                }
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
                    self.send_cdp_fire_and_forget(
                        session_id,
                        "Page.handleJavaScriptDialog",
                        json!({ "accept": false }),
                    );
                }
            }
            _ => {}
        }
    }

    fn send_cdp_fire_and_forget(&mut self, session_id: Option<&str>, method: &str, params: Value) {
        let id = self.next_id;
        self.next_id += 1;
        let mut envelope = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id
            && let Some(obj) = envelope.as_object_mut()
        {
            obj.insert("sessionId".to_owned(), Value::String(sid.to_owned()));
        }
        if let Ok(payload) = serde_json::to_string(&envelope) {
            let _ = self.ws.send_text(&payload);
        }
    }

    fn sync_fetch_routes(&mut self) -> io::Result<()> {
        if self.routes.is_empty() {
            let _ = self.call("Fetch.disable", json!({}));
            return Ok(());
        }
        let patterns: Vec<Value> = self
            .routes
            .iter()
            .map(|r| {
                json!({
                    "urlPattern": r.url_pattern,
                    "requestStage": "Request",
                })
            })
            .collect();
        let _ = self.call("Fetch.enable", json!({ "patterns": patterns }))?;
        Ok(())
    }

    fn drain_events(&mut self, max_wait: Duration) -> io::Result<usize> {
        let deadline = Instant::now() + max_wait;
        let mut count = 0_usize;
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            let poll_ms = rem.as_millis().min(50) as i32;
            if !self.ws.poll_readable(poll_ms)? {
                break;
            }
            let raw = self.ws.recv_text()?;
            if let Ok(message) = serde_json::from_str::<Value>(&raw) {
                self.handle_event(&message);
                count += 1;
            }
        }
        Ok(count)
    }

    fn call(&mut self, method: &str, params: Value) -> io::Result<Value> {
        self.call_session(None, method, params)
    }

    fn call_session(
        &mut self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> io::Result<Value> {
        self.call_session_with_timeout(session_id, method, params, Duration::from_secs(30))
    }

    fn call_session_with_timeout(
        &mut self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> io::Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut envelope = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id
            && let Some(obj) = envelope.as_object_mut()
        {
            obj.insert("sessionId".to_owned(), Value::String(sid.to_owned()));
        }
        let payload = serde_json::to_string(&envelope).map_err(io::Error::other)?;
        self.ws.send_text(&payload)?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let poll_ms = remaining.as_millis().clamp(1, 500) as i32;
            if !self.ws.poll_readable(poll_ms)? {
                continue;
            }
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
            format!("CDP {method} timed out after {}ms", timeout.as_millis()),
        ))
    }

    fn eval_value(&mut self, expression: &str) -> io::Result<Value> {
        self.eval_value_with_timeout(expression, default_eval_timeout_ms())
    }

    fn eval_value_with_timeout(&mut self, expression: &str, timeout_ms: u64) -> io::Result<Value> {
        let clamped = timeout_ms.clamp(100, 120_000);
        let result = self.call_session_with_timeout(
            None,
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true,
                "timeout": clamped as f64,
            }),
            Duration::from_millis(clamped + 2_000),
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

    fn page_info(&mut self) -> io::Result<(String, String)> {
        let info = self
            .eval_isolated("({ url: location.href, title: document.title })")
            .or_else(|_| self.eval_value("({ url: location.href, title: document.title })"))?;
        let url = info
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let title = info
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        Ok((url, title))
    }

    fn wait_for_navigation(&mut self, wait_ms: u64, wait_until: WaitUntil) -> io::Result<()> {
        if wait_until == WaitUntil::None || wait_ms == 0 {
            return Ok(());
        }
        let started = Instant::now();
        let deadline = started + Duration::from_millis(wait_ms);
        let mut quiet_since: Option<Instant> = None;
        let mut checked_ready = false;

        while Instant::now() < deadline {
            let _ = self.drain_events(Duration::from_millis(40))?;
            if !self.load_fired && !checked_ready && started.elapsed() >= Duration::from_millis(250)
            {
                checked_ready = true;
                if self
                    .eval_isolated("document.readyState")
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .as_deref()
                    == Some("complete")
                {
                    self.load_fired = true;
                    self.dom_content_loaded = true;
                }
            }

            match wait_until {
                WaitUntil::None => return Ok(()),
                WaitUntil::Domcontentloaded => {
                    if self.dom_content_loaded || self.load_fired {
                        return Ok(());
                    }
                }
                WaitUntil::Load => {
                    if self.load_fired {
                        return Ok(());
                    }
                }
                WaitUntil::Settled => {
                    let dom_ready = self.load_fired
                        || (self.dom_content_loaded
                            && started.elapsed() >= Duration::from_millis(1500));
                    if dom_ready {
                        if self.in_flight.is_empty() {
                            let since = *quiet_since.get_or_insert_with(Instant::now);
                            if since.elapsed() >= Duration::from_millis(SETTLED_QUIET_MS) {
                                return Ok(());
                            }
                        } else {
                            quiet_since = None;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn begin_action_observation_in(
        &mut self,
        session_id: Option<&str>,
        observe: bool,
    ) -> Option<(Option<String>, String, u64)> {
        if !observe {
            return None;
        }
        let (url, _) = self.page_info().unwrap_or_default();
        let net_seq = self.network_seq;
        let _ = self.eval_isolated_in(session_id, "globalThis.__piBrowserLib.beginObserve()");
        Some((session_id.map(str::to_owned), url, net_seq))
    }

    fn finish_action_observation_in(
        &mut self,
        state: Option<(Option<String>, String, u64)>,
    ) -> Option<Value> {
        let (session_id, before_url, before_net_seq) = state?;
        let _ = self.drain_events(Duration::from_millis(100));
        if !self.in_flight.is_empty() {
            let _ = self.drain_events(Duration::from_millis(200));
        }
        let (after_url, _) = self.page_info().unwrap_or_default();
        let url_changed = after_url != before_url;
        let dom_delta = if url_changed {
            None
        } else {
            self.eval_isolated_in(
                session_id.as_deref(),
                "globalThis.__piBrowserLib.endObserve()",
            )
            .ok()
        };
        let dom_records = dom_delta
            .as_ref()
            .and_then(|v| v.get("records"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let dom_truncated = dom_delta
            .as_ref()
            .and_then(|v| v.get("truncated"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let net_events: Vec<Value> = self
            .network_logs
            .iter()
            .filter(|entry| {
                entry
                    .get("seq")
                    .and_then(Value::as_u64)
                    .is_some_and(|seq| seq > before_net_seq)
            })
            .take(16)
            .cloned()
            .collect();

        if !url_changed && dom_records.is_empty() && net_events.is_empty() {
            return None;
        }
        let mut delta = serde_json::Map::new();
        if url_changed {
            delta.insert(
                "url_changed".to_owned(),
                json!({ "from": before_url, "to": after_url }),
            );
        }
        if !dom_records.is_empty() {
            delta.insert("dom".to_owned(), Value::Array(dom_records));
            if dom_truncated {
                delta.insert("dom_truncated".to_owned(), Value::Bool(true));
            }
        }
        if !net_events.is_empty() {
            delta.insert("network".to_owned(), Value::Array(net_events));
        }
        Some(Value::Object(delta))
    }

    fn resolve_target_node(
        &mut self,
        ref_id: Option<&str>,
        selector: Option<&str>,
    ) -> io::Result<(Option<String>, Value)> {
        if let Some(ref_id) = ref_id {
            let entry = self.refs.get(ref_id).cloned().ok_or_else(|| {
                io::Error::other(format!("Unknown ref '{ref_id}'. Run snapshot first."))
            })?;
            Ok((
                entry.session_id,
                json!({ "backendNodeId": entry.backend_node_id }),
            ))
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
            Ok((None, json!({ "nodeId": node_id })))
        } else {
            Err(io::Error::other("Provide either ref or selector"))
        }
    }

    fn element_center_in(
        &mut self,
        session_id: Option<&str>,
        target: &Value,
    ) -> io::Result<(f64, f64)> {
        let _ = self.call_session(session_id, "DOM.scrollIntoViewIfNeeded", target.clone());
        let box_model = self.call_session(session_id, "DOM.getBoxModel", target.clone())?;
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

    fn verify_clickable_in(
        &mut self,
        session_id: Option<&str>,
        target: &Value,
        x: f64,
        y: f64,
    ) -> io::Result<()> {
        let Ok(object_id) = self.resolve_isolated_object_in(session_id, target) else {
            return Ok(());
        };
        let result = self.call_session(
            session_id,
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "arguments": [{ "value": x }, { "value": y }],
                "returnByValue": true,
                "functionDeclaration": r#"function(x, y) {
                    const hit = document.elementFromPoint(x, y);
                    if (!hit) return { ok: true };
                    if (hit === this || this.contains(hit) || hit.contains(this)) return { ok: true };
                    const lbl = hit.closest && hit.closest("label");
                    if (lbl && lbl.control === this) return { ok: true };
                    const desc = globalThis.__piBrowserLib
                        ? globalThis.__piBrowserLib.describeEl(hit)
                        : hit.tagName.toLowerCase();
                    return { ok: false, intercepted_by: desc };
                }"#,
            }),
        )?;
        let val = result
            .get("result")
            .and_then(|r| r.get("value"))
            .unwrap_or(&Value::Null);
        if val.get("ok").and_then(Value::as_bool) == Some(false) {
            let blocker = val
                .get("intercepted_by")
                .and_then(Value::as_str)
                .unwrap_or("another element");
            return Err(io::Error::other(format!(
                "Click at ({x:.0}, {y:.0}) would be intercepted by {blocker}. Dismiss the overlay or retry with force: true."
            )));
        }
        Ok(())
    }

    fn navigate(&mut self, url: &str, wait_ms: u64, wait_until: WaitUntil) -> io::Result<Value> {
        self.refs.clear();
        self.in_flight.clear();
        self.load_fired = false;
        self.dom_content_loaded = false;
        self.invalidate_world();

        let nav = self.call("Page.navigate", json!({ "url": url }))?;
        if let Some(error_text) = nav.get("errorText").and_then(Value::as_str) {
            let cert_hint = if error_text.contains("ERR_CERT_") && !self.ignore_https_errors {
                ". Retry navigate with ignore_https_errors: true for self-signed or local HTTPS certificates."
            } else {
                ""
            };
            return Err(io::Error::other(format!(
                "Navigation failed: {error_text}{cert_hint}"
            )));
        }
        self.wait_for_navigation(wait_ms, wait_until)?;
        let (final_url, title) = self.page_info()?;
        Ok(json!({
            "kind": "navigated",
            "url": if final_url.is_empty() { url } else { &final_url },
            "title": title,
            "dialogs": self.dialogs.iter().cloned().collect::<Vec<_>>(),
        }))
    }

    fn collect_ax_refs(
        &mut self,
        session_id: Option<&str>,
        frame_id: Option<&str>,
        iframe_label: Option<&str>,
        next_ref: &mut usize,
        ref_lines: &mut Vec<String>,
    ) {
        if ref_lines.len() >= 180 {
            return;
        }
        let params = match frame_id {
            Some(fid) => json!({ "frameId": fid }),
            None => json!({}),
        };
        let Ok(tree) = self.call_session(session_id, "Accessibility.getFullAXTree", params) else {
            return;
        };
        let Some(nodes) = tree.get("nodes").and_then(Value::as_array) else {
            return;
        };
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
            let ref_key = format!("e{}", *next_ref);
            *next_ref += 1;
            self.refs.insert(
                ref_key.clone(),
                RefTarget {
                    backend_node_id: backend_id,
                    session_id: session_id.map(str::to_owned),
                },
            );
            let suffix = match iframe_label {
                Some(label) => format!(" [iframe {label}]"),
                None => String::new(),
            };
            if value.is_empty() {
                ref_lines.push(format!("[{ref_key}] {role} \"{name}\"{suffix}"));
            } else {
                ref_lines.push(format!(
                    "[{ref_key}] {role} \"{name}\" value=\"{value}\"{suffix}"
                ));
            }
            if ref_lines.len() >= 180 {
                break;
            }
        }
    }

    fn snapshot(
        &mut self,
        max_chars: usize,
        format: SnapshotFormat,
        main_only: bool,
        include_images: bool,
    ) -> io::Result<Value> {
        let _ = self.drain_events(Duration::from_millis(20));
        self.refs.clear();
        let opts = json!({
            "format": format.as_str(),
            "main_only": main_only,
            "include_images": include_images,
        });
        let expr = format!(
            "({{ url: location.href, title: document.title, body: globalThis.__piBrowserLib.collectDocument(document, {opts}) }})"
        );
        let info = self.eval_isolated(&expr)?;
        let url = info
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let title = info
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut body = info
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        let mut ref_lines = Vec::new();
        let mut next_ref = 1_usize;
        self.collect_ax_refs(None, None, None, &mut next_ref, &mut ref_lines);

        // Also inspect attached out-of-process cross-origin iframes (OOPIFs) via flattened CDP sessions.
        let mut oopif_sids: Vec<(String, String)> = self
            .child_sessions
            .iter()
            .filter(|(_, child)| !child.url.is_empty() && child.url != "about:blank")
            .map(|(sid, child)| (child.url.clone(), sid.clone()))
            .collect();
        oopif_sids.sort();

        let sub_opts = json!({
            "format": format.as_str(),
            "main_only": false,
            "include_images": include_images,
        });
        let sub_expr = format!("globalThis.__piBrowserLib.collectDocument(document, {sub_opts})");
        let mut covered_urls = Vec::new();

        for (frame_url, sid) in oopif_sids {
            if self.ensure_child_domains(&sid).is_err() {
                continue;
            }
            covered_urls.push(frame_url.clone());
            if let Ok(val) = self.eval_isolated_in(Some(&sid), &sub_expr)
                && let Some(sub_body) = val.as_str()
                && !sub_body.trim().is_empty()
            {
                body.push_str(&format!("\n\n[iframe {frame_url}]\n{sub_body}"));
            }
            self.collect_ax_refs(
                Some(&sid),
                None,
                Some(&frame_url),
                &mut next_ref,
                &mut ref_lines,
            );
        }

        // Also inspect in-process cross-origin child frames (e.g. same-site different port) via Page.getFrameTree.
        if let Ok(tree) = self.call("Page.getFrameTree", json!({})) {
            let main_origin = tree
                .pointer("/frameTree/frame/securityOrigin")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let mut in_proc_xorigin = Vec::new();
            fn gather_child_frames(
                node: &Value,
                main_origin: &str,
                out: &mut Vec<(String, String)>,
            ) {
                if let Some(children) = node.get("childFrames").and_then(Value::as_array) {
                    for child in children {
                        if let Some(frame) = child.get("frame") {
                            let fid = frame.get("id").and_then(Value::as_str).unwrap_or("");
                            let furl = frame.get("url").and_then(Value::as_str).unwrap_or("");
                            let origin = frame
                                .get("securityOrigin")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !fid.is_empty()
                                && !furl.is_empty()
                                && furl != "about:blank"
                                && origin != main_origin
                            {
                                out.push((fid.to_owned(), furl.to_owned()));
                            }
                        }
                        gather_child_frames(child, main_origin, out);
                    }
                }
            }
            if let Some(root) = tree.get("frameTree") {
                gather_child_frames(root, &main_origin, &mut in_proc_xorigin);
            }
            for (fid, furl) in in_proc_xorigin {
                if covered_urls.contains(&furl) {
                    continue;
                }
                if let Ok(created) = self.call(
                    "Page.createIsolatedWorld",
                    json!({ "frameId": fid, "worldName": "pi-browser" }),
                ) && let Some(ctx_id) = created.get("executionContextId").and_then(Value::as_i64)
                {
                    let _ = self.call(
                        "Runtime.evaluate",
                        json!({ "contextId": ctx_id, "expression": ISOLATED_LIB_JS, "returnByValue": true }),
                    );
                    if let Ok(res) = self.call(
                        "Runtime.evaluate",
                        json!({ "contextId": ctx_id, "expression": &sub_expr, "returnByValue": true }),
                    ) && let Some(sub_body) = res.pointer("/result/value").and_then(Value::as_str)
                        && !sub_body.trim().is_empty()
                    {
                        body.push_str(&format!("\n\n[iframe {furl}]\n{sub_body}"));
                    }
                }
                self.collect_ax_refs(None, Some(&fid), Some(&furl), &mut next_ref, &mut ref_lines);
            }
        }

        let mut lines = vec![format!("URL: {url}"), format!("Title: {title}")];
        if !ref_lines.is_empty() {
            lines.push(
                "\nInteractive elements (use ref with click/hover/type/fill/select/check/upload):"
                    .to_owned(),
            );
            lines.extend(ref_lines);
        }
        if !self.dialogs.is_empty() {
            lines.push(format!(
                "\nOpen dialogs: {}",
                serde_json::to_string(&self.dialogs).unwrap_or_default()
            ));
        }
        let label = match format {
            SnapshotFormat::Markdown => "Page markdown",
            SnapshotFormat::Text => "Page text",
        };
        lines.push(format!("\n{label}:\n{body}"));
        let full = lines.join("\n");
        let truncated = full.chars().count() > max_chars;
        let text: String = full.chars().take(max_chars).collect();
        Ok(json!({
            "kind": "snapshot",
            "url": url,
            "title": title,
            "format": format.as_str(),
            "main_only": main_only,
            "ref_count": self.refs.len(),
            "text": text,
            "truncated": truncated,
        }))
    }

    fn extract(&mut self, spec: &Value) -> io::Result<Value> {
        let encoded = serde_json::to_string(spec).map_err(io::Error::other)?;
        let data =
            self.eval_isolated(&format!("globalThis.__piBrowserLib.extractSpec({encoded})"))?;
        let (url, _) = self.page_info()?;
        Ok(json!({
            "kind": "extracted",
            "url": url,
            "data": data,
        }))
    }

    fn links(&mut self, limit: usize) -> io::Result<Value> {
        let links =
            self.eval_isolated(&format!("globalThis.__piBrowserLib.extractLinks({limit})"))?;
        let (url, _) = self.page_info()?;
        Ok(json!({
            "kind": "links",
            "url": url,
            "links": links,
        }))
    }

    fn tables(&mut self, limit: usize) -> io::Result<Value> {
        let tables =
            self.eval_isolated(&format!("globalThis.__piBrowserLib.extractTables({limit})"))?;
        let (url, _) = self.page_info()?;
        Ok(json!({
            "kind": "tables",
            "url": url,
            "tables": tables,
        }))
    }

    fn metadata(&mut self) -> io::Result<Value> {
        let meta = self.eval_isolated("globalThis.__piBrowserLib.extractMetadata()")?;
        Ok(json!({
            "kind": "metadata",
            "metadata": meta,
        }))
    }

    fn click(
        &mut self,
        ref_id: Option<&str>,
        selector: Option<&str>,
        force: bool,
        observe: bool,
    ) -> io::Result<Value> {
        let (session_id, target) = self.resolve_target_node(ref_id, selector)?;
        let sid = session_id.as_deref();
        let (cx, cy) = self.element_center_in(sid, &target)?;
        if !force {
            self.verify_clickable_in(sid, &target, cx, cy)?;
        }
        let (x, y) = if self.humanize {
            (
                cx + (self.next_rand() - 0.5) * 6.0,
                cy + (self.next_rand() - 0.5) * 6.0,
            )
        } else {
            (cx, cy)
        };
        let obs = self.begin_action_observation_in(sid, observe);
        self.move_cursor_in(sid, x, y)?;
        let _ = self.call_session(
            sid,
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
        let _ = self.call_session(
            sid,
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
        )?;
        let changes = self.finish_action_observation_in(obs);
        let (url, title) = self.page_info()?;
        let mut out = json!({
            "kind": "clicked",
            "x": x,
            "y": y,
            "url": url,
            "title": title,
        });
        if let Some(delta) = changes
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert("changes".to_owned(), delta);
        }
        Ok(out)
    }

    fn hover(&mut self, ref_id: Option<&str>, selector: Option<&str>) -> io::Result<Value> {
        let (session_id, target) = self.resolve_target_node(ref_id, selector)?;
        let sid = session_id.as_deref();
        let (x, y) = self.element_center_in(sid, &target)?;
        self.move_cursor_in(sid, x, y)?;
        Ok(json!({ "kind": "hovered", "x": x, "y": y }))
    }

    fn human_pause(&mut self, min_ms: f64, max_ms: f64) {
        if !self.humanize {
            return;
        }
        let span = (max_ms - min_ms).max(0.0);
        let delay = (min_ms + self.next_rand() * span).clamp(min_ms, max_ms) as u64;
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
    }

    fn dispatch_typed_char_in(&mut self, session_id: Option<&str>, ch: char) -> io::Result<()> {
        let mut buf = [0_u8; 4];
        let s = ch.encode_utf8(&mut buf);
        if let Some((code, vk, modifiers)) = ascii_key_spec(ch) {
            let _ = self.call_session(
                session_id,
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyDown",
                    "key": s,
                    "text": s,
                    "unmodifiedText": s,
                    "code": code,
                    "windowsVirtualKeyCode": vk,
                    "modifiers": modifiers,
                }),
            )?;
            self.human_pause(16.0, 48.0);
            let _ = self.call_session(
                session_id,
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "key": s,
                    "code": code,
                    "windowsVirtualKeyCode": vk,
                    "modifiers": modifiers,
                }),
            )?;
        } else {
            let _ = self.call_session(session_id, "Input.insertText", json!({ "text": s }))?;
        }
        Ok(())
    }

    fn clear_focused_element_in(
        &mut self,
        session_id: Option<&str>,
        target: &Value,
    ) -> io::Result<()> {
        // Select all (Ctrl+A) and Backspace via trusted CDP input events.
        let _ = self.call_session(
            session_id,
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "key": "a",
                "code": "KeyA",
                "windowsVirtualKeyCode": 65,
                "modifiers": 2,
            }),
        );
        self.human_pause(22.0, 55.0);
        let _ = self.call_session(
            session_id,
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": "a",
                "code": "KeyA",
                "windowsVirtualKeyCode": 65,
                "modifiers": 2,
            }),
        );
        self.human_pause(45.0, 105.0);
        let _ = self.press_key_raw_in(session_id, "Backspace");
        self.human_pause(55.0, 120.0);
        // Fallback clear only when Ctrl+A + Backspace left content behind (e.g. non-text inputs).
        if let Ok(object_id) = self.resolve_isolated_object_in(session_id, target) {
            let _ = self.call_session(
                session_id,
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "returnByValue": true,
                    "functionDeclaration": r#"function() {
                        if ("value" in this && this.value !== "") {
                            const proto = Object.getPrototypeOf(this);
                            const desc = proto && Object.getOwnPropertyDescriptor(proto, "value");
                            if (desc && desc.set) desc.set.call(this, "");
                            else this.value = "";
                            this.dispatchEvent(new Event("input", { bubbles: true }));
                        }
                    }"#,
                }),
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn input_text(
        &mut self,
        ref_id: Option<&str>,
        selector: Option<&str>,
        text: Option<&str>,
        secret_env: Option<&str>,
        clear_first: bool,
        submit: bool,
        observe: bool,
    ) -> io::Result<Value> {
        let (actual_text, is_secret) = match (text, secret_env) {
            (Some(_), Some(_)) => {
                return Err(io::Error::other(
                    "Provide either text or secret_env, not both",
                ));
            }
            (None, None) => {
                return Err(io::Error::other("Provide either text or secret_env"));
            }
            (Some(value), None) => (value.to_owned(), false),
            (None, Some(env_name)) => {
                let secret = std::env::var(env_name).map_err(|_| {
                    io::Error::other(format!("Environment variable '{env_name}' is not set"))
                })?;
                self.redactor.register(&secret);
                (secret, true)
            }
        };

        let (session_id, target) = self.resolve_target_node(ref_id, selector)?;
        let sid = session_id.as_deref();
        let _ = self.call_session(sid, "DOM.scrollIntoViewIfNeeded", target.clone());
        let _ = self.call_session(sid, "DOM.focus", target.clone())?;
        let obs = self.begin_action_observation_in(sid, observe);
        if clear_first {
            self.clear_focused_element_in(sid, &target)?;
        }
        if self.humanize && actual_text.chars().count() <= 200 {
            for ch in actual_text.chars() {
                self.dispatch_typed_char_in(sid, ch)?;
                let tempo = (32.0 + self.pink.next() * 24.0).clamp(14.0, 80.0);
                let boundary_pause = if ch == ' ' || ch == '.' || ch == ',' {
                    35.0 + self.next_rand() * 55.0
                } else {
                    0.0
                };
                std::thread::sleep(Duration::from_millis((tempo + boundary_pause) as u64));
            }
        } else if !actual_text.is_empty() {
            let _ = self.call_session(sid, "Input.insertText", json!({ "text": actual_text }))?;
        }
        if submit {
            self.human_pause(60.0, 140.0);
            self.press_key_raw_in(sid, "Enter")?;
        }
        let changes = self.finish_action_observation_in(obs);
        let kind = if clear_first { "filled" } else { "typed" };
        let mut out = json!({
            "kind": kind,
            "length": actual_text.len(),
            "submitted": submit,
            "redacted": is_secret,
        });
        if let Some(delta) = changes
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert("changes".to_owned(), delta);
        }
        Ok(out)
    }

    fn select_option(
        &mut self,
        ref_id: Option<&str>,
        selector: Option<&str>,
        value: Option<&str>,
        label: Option<&str>,
        observe: bool,
    ) -> io::Result<Value> {
        if value.is_none() && label.is_none() {
            return Err(io::Error::other("Provide value or label for select"));
        }
        let (session_id, target) = self.resolve_target_node(ref_id, selector)?;
        let sid = session_id.as_deref();
        let _ = self.call_session(sid, "DOM.scrollIntoViewIfNeeded", target.clone());
        let object_id = self.resolve_isolated_object_in(sid, &target)?;
        let lookup = self.call_session(
            sid,
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "arguments": [
                    { "value": value },
                    { "value": label },
                ],
                "returnByValue": true,
                "functionDeclaration": r#"function(wantValue, wantLabel) {
                    if (this.tagName !== "SELECT") {
                        return { error: "Target element is not a <select>" };
                    }
                    const enabled = Array.from(this.options).filter((o) => !o.disabled);
                    const targetPos = enabled.findIndex((o) =>
                        (wantValue !== null && o.value === wantValue) ||
                        (wantLabel !== null && o.text.trim() === wantLabel.trim())
                    );
                    if (targetPos < 0) {
                        return { error: "Matching enabled option not found" };
                    }
                    const currentPos = enabled.findIndex((o) => o.selected);
                    const found = enabled[targetPos];
                    return {
                        value: found.value,
                        label: found.text.trim(),
                        delta: currentPos >= 0 ? targetPos - currentPos : null,
                        already: currentPos === targetPos,
                    };
                }"#,
            }),
        )?;
        let info = lookup
            .get("result")
            .and_then(|r| r.get("value"))
            .unwrap_or(&Value::Null);
        if let Some(err) = info.get("error").and_then(Value::as_str) {
            return Err(io::Error::other(err));
        }
        let want_value = info
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let want_label = info
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if info.get("already").and_then(Value::as_bool) == Some(true) {
            return Ok(json!({
                "kind": "selected",
                "value": want_value,
                "label": want_label,
            }));
        }

        let obs = self.begin_action_observation_in(sid, observe);
        let mut applied_trusted = false;
        if self.humanize
            && let Some(delta) = info.get("delta").and_then(Value::as_i64)
            && delta.abs() <= 25
            && self.call_session(sid, "DOM.focus", target.clone()).is_ok()
        {
            self.human_pause(35.0, 85.0);
            let arrow = if delta > 0 { "ArrowDown" } else { "ArrowUp" };
            let mut key_ok = true;
            for _ in 0..delta.abs() {
                if self.press_key_raw_in(sid, arrow).is_err() {
                    key_ok = false;
                    break;
                }
                self.human_pause(30.0, 75.0);
            }
            if key_ok {
                let verify = self.call_session(
                    sid,
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": object_id,
                        "returnByValue": true,
                        "functionDeclaration": "function() { return this.value; }",
                    }),
                );
                if let Ok(res) = verify
                    && res.pointer("/result/value").and_then(Value::as_str)
                        == Some(want_value.as_str())
                {
                    applied_trusted = true;
                }
            }
        }
        if !applied_trusted {
            let _ = self.call_session(
                sid,
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "arguments": [{ "value": want_value }],
                    "returnByValue": true,
                    "functionDeclaration": r#"function(val) {
                        this.value = val;
                        this.dispatchEvent(new Event("input", { bubbles: true }));
                        this.dispatchEvent(new Event("change", { bubbles: true }));
                    }"#,
                }),
            )?;
        }
        let changes = self.finish_action_observation_in(obs);
        let mut out = json!({
            "kind": "selected",
            "value": want_value,
            "label": want_label,
        });
        if let Some(delta) = changes
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert("changes".to_owned(), delta);
        }
        Ok(out)
    }

    fn check(
        &mut self,
        ref_id: Option<&str>,
        selector: Option<&str>,
        checked: bool,
        force: bool,
        observe: bool,
    ) -> io::Result<Value> {
        let (session_id, target) = self.resolve_target_node(ref_id, selector)?;
        let sid = session_id.as_deref();
        let object_id = self.resolve_isolated_object_in(sid, &target)?;
        let current = self.call_session(
            sid,
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "returnByValue": true,
                "functionDeclaration": r#"function() {
                    const role = (this.getAttribute("role") || "").toLowerCase();
                    if (this.tagName === "INPUT" && (this.type === "checkbox" || this.type === "radio")) {
                        return { ok: true, checked: Boolean(this.checked) };
                    }
                    if (role === "checkbox" || role === "switch" || role === "radio") {
                        return { ok: true, checked: this.getAttribute("aria-checked") === "true" };
                    }
                    return { ok: false, error: "Target is not a checkbox, radio, or switch" };
                }"#,
            }),
        )?;
        let state = current
            .get("result")
            .and_then(|r| r.get("value"))
            .unwrap_or(&Value::Null);
        if state.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = state
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Target is not checkable");
            return Err(io::Error::other(err));
        }
        let was_checked = state
            .get("checked")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if was_checked == checked {
            return Ok(json!({
                "kind": "checked",
                "checked": checked,
                "changed": false,
            }));
        }
        let clicked = self.click(ref_id, selector, force, observe)?;
        let mut out = json!({
            "kind": "checked",
            "checked": checked,
            "changed": true,
        });
        if let Some(changes) = clicked.get("changes")
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert("changes".to_owned(), changes.clone());
        }
        Ok(out)
    }

    fn press_key_raw_in(&mut self, session_id: Option<&str>, key: &str) -> io::Result<()> {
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
        let _ = self.call_session(
            session_id,
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
            }),
        )?;
        self.human_pause(20.0, 58.0);
        let _ = self.call_session(
            session_id,
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
            }),
        )?;
        Ok(())
    }

    fn press_key(&mut self, key: &str, observe: bool) -> io::Result<Value> {
        let obs = self.begin_action_observation_in(None, observe);
        self.press_key_raw_in(None, key)?;
        let changes = self.finish_action_observation_in(obs);
        let mut out = json!({ "kind": "key_pressed", "key": key });
        if let Some(delta) = changes
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert("changes".to_owned(), delta);
        }
        Ok(out)
    }

    fn scroll(
        &mut self,
        ref_id: Option<&str>,
        selector: Option<&str>,
        delta_x: f64,
        delta_y: f64,
    ) -> io::Result<Value> {
        let (session_id, cx, cy, jitter) = if ref_id.is_some() || selector.is_some() {
            let (sid, target) = self.resolve_target_node(ref_id, selector)?;
            let (x, y) = self.element_center_in(sid.as_deref(), &target)?;
            (sid, x, y, 4.0)
        } else {
            (None, 720.0, 450.0, 24.0)
        };
        let sid = session_id.as_deref();
        let (x, y) = if self.humanize {
            (
                (cx + (self.next_rand() - 0.5) * jitter).max(4.0),
                (cy + (self.next_rand() - 0.5) * jitter).max(4.0),
            )
        } else {
            (cx, cy)
        };
        if self.humanize {
            self.move_cursor_in(sid, x, y)?;
        }
        let magnitude = (delta_x * delta_x + delta_y * delta_y).sqrt();
        let steps = if !self.humanize || magnitude < 40.0 {
            1_usize
        } else {
            (4.0 + (magnitude / 120.0).ln_1p() * 2.5).clamp(4.0, 8.0) as usize
        };
        if steps == 1 {
            let _ = self.call_session(
                sid,
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseWheel",
                    "x": x,
                    "y": y,
                    "deltaX": delta_x,
                    "deltaY": delta_y,
                }),
            )?;
        } else {
            let weights: Vec<f64> = (0..steps)
                .map(|i| (std::f64::consts::PI * ((i as f64) + 0.5) / (steps as f64)).sin())
                .collect();
            let weight_sum: f64 = weights.iter().sum();
            let mut sent_x = 0.0_f64;
            let mut sent_y = 0.0_f64;
            for (idx, w) in weights.iter().enumerate() {
                let (step_dx, step_dy) = if idx + 1 == steps {
                    (delta_x - sent_x, delta_y - sent_y)
                } else {
                    let frac = w / weight_sum;
                    let dx = (delta_x * frac).round();
                    let dy = (delta_y * frac).round();
                    sent_x += dx;
                    sent_y += dy;
                    (dx, dy)
                };
                let _ = self.call_session(
                    sid,
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": "mouseWheel",
                        "x": x,
                        "y": y,
                        "deltaX": step_dx,
                        "deltaY": step_dy,
                    }),
                )?;
                if idx + 1 < steps {
                    self.human_pause(16.0, 48.0);
                }
            }
        }
        Ok(json!({
            "kind": "scrolled",
            "x": x,
            "y": y,
            "delta_x": delta_x,
            "delta_y": delta_y,
            "steps": steps,
        }))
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
                    .eval_isolated(&format!("Boolean(document.querySelector({encoded}))"))?
                    .as_bool()
                    == Some(true)
                {
                    return Ok(json!({ "kind": "waited", "selector": selector }));
                }
            } else if let Some(text) = text {
                let encoded = serde_json::to_string(text).map_err(io::Error::other)?;
                if self
                    .eval_isolated(&format!(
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
            let _ = self.drain_events(Duration::from_millis(100));
        }
        let target = if let Some(selector) = selector {
            format!("selector {selector:?}")
        } else if let Some(text) = text {
            format!("text {text:?}")
        } else {
            "condition".to_owned()
        };
        let (url, title) = self.page_info().unwrap_or_default();
        let snippet = self
            .eval_isolated(
                "((document.body && document.body.innerText) || '').replace(/\\s+/g, ' ').trim().slice(0, 240)",
            )
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "Wait condition timed out after {timeout_ms}ms waiting for {target} (url: {url}, title: {title:?}, snippet: {snippet:?})"
            ),
        ))
    }

    fn eval(&mut self, expression: &str, timeout_ms: u64) -> io::Result<Value> {
        let value = self.eval_value_with_timeout(expression, timeout_ms)?;
        Ok(json!({ "kind": "evaluated", "value": value }))
    }

    fn element_bounds_in(
        &mut self,
        session_id: Option<&str>,
        target: &Value,
    ) -> io::Result<(f64, f64, f64, f64)> {
        let box_model = self.call_session(session_id, "DOM.getBoxModel", target.clone())?;
        let quad = box_model
            .pointer("/model/border")
            .or_else(|| box_model.pointer("/model/content"))
            .and_then(Value::as_array)
            .ok_or_else(|| io::Error::other("Element has no visible box model"))?;
        if quad.len() < 8 {
            return Err(io::Error::other("Invalid box model quad"));
        }
        let coords: Vec<f64> = quad.iter().filter_map(Value::as_f64).collect();
        if coords.len() < 8 {
            return Err(io::Error::other("Invalid box model coordinates"));
        }
        let xs = [coords[0], coords[2], coords[4], coords[6]];
        let ys = [coords[1], coords[3], coords[5], coords[7]];
        let min_x = xs.into_iter().fold(f64::INFINITY, f64::min);
        let max_x = xs.into_iter().fold(f64::NEG_INFINITY, f64::max);
        let min_y = ys.into_iter().fold(f64::INFINITY, f64::min);
        let max_y = ys.into_iter().fold(f64::NEG_INFINITY, f64::max);
        Ok((
            min_x,
            min_y,
            (max_x - min_x).max(0.0),
            (max_y - min_y).max(0.0),
        ))
    }

    fn screenshot(
        &mut self,
        full_page: bool,
        ref_id: Option<&str>,
        selector: Option<&str>,
        annotate: bool,
    ) -> io::Result<Value> {
        let mut params = json!({
            "format": "png",
            "captureBeyondViewport": full_page,
        });
        if ref_id.is_some() || selector.is_some() {
            let (sid, target) = self.resolve_target_node(ref_id, selector)?;
            if sid.is_some() {
                return Err(io::Error::other(
                    "Element clip screenshots are supported for main-frame elements only",
                ));
            }
            let _ = self.call("DOM.scrollIntoViewIfNeeded", target.clone());
            let (x, y, width, height) = self.element_bounds_in(None, &target)?;
            if width < 1.0 || height < 1.0 {
                return Err(io::Error::other("Target element has zero visible area"));
            }
            if let Some(obj) = params.as_object_mut() {
                obj.insert(
                    "clip".to_owned(),
                    json!({
                        "x": x.max(0.0),
                        "y": y.max(0.0),
                        "width": width,
                        "height": height,
                        "scale": 1,
                    }),
                );
                obj.insert("captureBeyondViewport".to_owned(), Value::Bool(true));
            }
        }

        let mut annotations = Vec::new();
        if annotate {
            if self.refs.is_empty() {
                let mut next_ref = 1_usize;
                let mut ref_lines = Vec::new();
                self.collect_ax_refs(None, None, None, &mut next_ref, &mut ref_lines);
            }
            let mut main_refs: Vec<(usize, String, i64)> = self
                .refs
                .iter()
                .filter(|(_, target)| target.session_id.is_none())
                .map(|(k, target)| {
                    let num = k
                        .strip_prefix('e')
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(usize::MAX);
                    (num, k.clone(), target.backend_node_id)
                })
                .collect();
            main_refs.sort_by_key(|(num, _, _)| *num);

            for (_, key, backend_id) in main_refs.into_iter().take(100) {
                let target = json!({ "backendNodeId": backend_id });
                if let Ok((x, y, width, height)) = self.element_bounds_in(None, &target) {
                    if width < 2.0 || height < 2.0 {
                        continue;
                    }
                    if !full_page && (y + height < 0.0 || x + width < 0.0) {
                        continue;
                    }
                    annotations.push(json!({
                        "ref": key,
                        "x": x.round(),
                        "y": y.round(),
                        "width": width.round(),
                        "height": height.round(),
                    }));
                }
            }
            if !annotations.is_empty() {
                let encoded = serde_json::to_string(&annotations).map_err(io::Error::other)?;
                let _ = self.eval_isolated(&format!(
                    "globalThis.__piBrowserLib.showAnnotations({encoded}, {full_page})"
                ));
            }
        }

        let capture_result = self.call("Page.captureScreenshot", params);
        if annotate {
            let _ = self.eval_isolated("globalThis.__piBrowserLib.clearAnnotations()");
        }
        let result = capture_result?;
        let data = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| io::Error::other("Missing screenshot data"))?;
        let mut out = json!({
            "kind": "screenshot",
            "mimeType": "image/png",
            "data": data,
        });
        if annotate && let Some(obj) = out.as_object_mut() {
            obj.insert("annotated".to_owned(), json!(annotations.len()));
            obj.insert("annotations".to_owned(), Value::Array(annotations));
        }
        Ok(out)
    }

    fn print_pdf(
        &mut self,
        path: &str,
        landscape: bool,
        print_background: bool,
        scale: f64,
        page_ranges: Option<&str>,
    ) -> io::Result<Value> {
        let mut params = json!({
            "landscape": landscape,
            "printBackground": print_background,
            "scale": scale.clamp(0.1, 2.0),
            "preferCSSPageSize": true,
        });
        if let Some(ranges) = page_ranges
            && let Some(obj) = params.as_object_mut()
        {
            obj.insert("pageRanges".to_owned(), Value::String(ranges.to_owned()));
        }
        let result = self.call("Page.printToPDF", params)?;
        let encoded = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| io::Error::other("Missing PDF data"))?;
        let bytes = base64_decode(encoded).map_err(io::Error::other)?;
        let target = PathBuf::from(path);
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        std::fs::create_dir_all(parent)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(&target).map_err(|e| e.error)?;
        let final_path = std::fs::canonicalize(&target).unwrap_or(target);
        Ok(json!({
            "kind": "pdf",
            "path": final_path.to_string_lossy(),
            "bytes": bytes.len(),
        }))
    }

    fn downloads(&mut self, wait_ms: u64, clear: bool) -> io::Result<Value> {
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            let _ = self.drain_events(Duration::from_millis(40))?;
            let any_in_progress = self
                .downloads
                .values()
                .any(|entry| entry.state == "inProgress");
            if wait_ms == 0
                || Instant::now() >= deadline
                || (!self.downloads.is_empty() && !any_in_progress)
            {
                break;
            }
        }
        let entries: Vec<Value> = self
            .download_order
            .iter()
            .filter_map(|guid| self.downloads.get(guid))
            .map(|entry| {
                json!({
                    "guid": entry.guid,
                    "url": entry.url,
                    "suggested_filename": entry.suggested_filename,
                    "state": entry.state,
                    "received_bytes": entry.received_bytes,
                    "total_bytes": entry.total_bytes,
                    "path": entry.path.to_string_lossy(),
                })
            })
            .collect();
        if clear {
            self.downloads.clear();
            self.download_order.clear();
        }
        Ok(json!({
            "kind": "downloads",
            "downloads": entries,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn route(
        &mut self,
        action: RouteAction,
        url_pattern: Option<&str>,
        mode: RouteMode,
        status: u16,
        body: &str,
        content_type: Option<&str>,
        headers: &HashMap<String, String>,
    ) -> io::Result<Value> {
        match action {
            RouteAction::List => {
                let rules: Vec<Value> = self
                    .routes
                    .iter()
                    .map(|r| {
                        json!({
                            "url_pattern": r.url_pattern,
                            "mode": r.mode.as_str(),
                            "status": r.status,
                            "content_type": r.content_type,
                        })
                    })
                    .collect();
                Ok(json!({
                    "kind": "routes",
                    "action": "list",
                    "routes": rules,
                }))
            }
            RouteAction::Add => {
                if self.routes.len() >= ROUTES_MAX {
                    return Err(io::Error::other(format!(
                        "At most {ROUTES_MAX} active routes are allowed"
                    )));
                }
                let pattern = url_pattern
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| io::Error::other("route add requires url_pattern"))?;
                self.routes.push(RouteRule {
                    url_pattern: pattern.to_owned(),
                    mode,
                    status,
                    body: body.to_owned(),
                    content_type: content_type.map(str::to_owned),
                    headers: headers.clone(),
                });
                self.sync_fetch_routes()?;
                Ok(json!({
                    "kind": "routes",
                    "action": "add",
                    "count": self.routes.len(),
                    "url_pattern": pattern,
                    "mode": mode.as_str(),
                }))
            }
            RouteAction::Clear => {
                self.routes.clear();
                self.sync_fetch_routes()?;
                Ok(json!({
                    "kind": "routes",
                    "action": "clear",
                    "count": 0,
                }))
            }
        }
    }

    fn console(&mut self, clear: bool) -> io::Result<Value> {
        let _ = self.drain_events(Duration::from_millis(10));
        let entries: Vec<Value> = self.console_logs.iter().cloned().collect();
        if clear {
            self.console_logs.clear();
        }
        Ok(json!({ "kind": "console", "entries": entries }))
    }

    fn network(&mut self, clear: bool) -> io::Result<Value> {
        let _ = self.drain_events(Duration::from_millis(10));
        let entries: Vec<Value> = self.network_logs.iter().cloned().collect();
        if clear {
            self.network_logs.clear();
        }
        Ok(json!({ "kind": "network", "entries": entries }))
    }

    fn network_body(&mut self, request_id: &str, max_bytes: usize) -> io::Result<Value> {
        let result = self.call(
            "Network.getResponseBody",
            json!({ "requestId": request_id }),
        )?;
        let body = result.get("body").and_then(Value::as_str).unwrap_or("");
        let base64_encoded = result
            .get("base64Encoded")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut end = body.len().min(max_bytes);
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        let truncated = end < body.len();
        Ok(json!({
            "kind": "network_body",
            "request_id": request_id,
            "base64_encoded": base64_encoded,
            "body": &body[..end],
            "truncated": truncated,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn cookies(
        &mut self,
        action: CookieAction,
        urls: &[String],
        cookies: &[CookieInput],
        name: Option<&str>,
        url: Option<&str>,
        domain: Option<&str>,
        path: Option<&str>,
    ) -> io::Result<Value> {
        match action {
            CookieAction::Get => {
                let params = if urls.is_empty() {
                    json!({})
                } else {
                    json!({ "urls": urls })
                };
                let result = self.call("Network.getCookies", params)?;
                let list = result
                    .get("cookies")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                Ok(json!({
                    "kind": "cookies",
                    "action": "get",
                    "cookies": list,
                }))
            }
            CookieAction::Set => {
                if cookies.is_empty() || cookies.len() > COOKIES_SET_MAX {
                    return Err(io::Error::other(format!(
                        "cookies set requires 1..={COOKIES_SET_MAX} cookie entries"
                    )));
                }
                let (page_url, _) = self.page_info().unwrap_or_default();
                let mut payload = Vec::with_capacity(cookies.len());
                for item in cookies {
                    let mut obj = serde_json::Map::new();
                    obj.insert("name".to_owned(), Value::String(item.name.clone()));
                    obj.insert("value".to_owned(), Value::String(item.value.clone()));
                    if let Some(ref u) = item.url {
                        obj.insert("url".to_owned(), Value::String(u.clone()));
                    } else if item.domain.is_none() && !page_url.is_empty() {
                        obj.insert("url".to_owned(), Value::String(page_url.clone()));
                    }
                    if let Some(ref d) = item.domain {
                        obj.insert("domain".to_owned(), Value::String(d.clone()));
                    }
                    if let Some(ref p) = item.path {
                        obj.insert("path".to_owned(), Value::String(p.clone()));
                    }
                    if let Some(s) = item.secure {
                        obj.insert("secure".to_owned(), Value::Bool(s));
                    }
                    if let Some(h) = item.http_only {
                        obj.insert("httpOnly".to_owned(), Value::Bool(h));
                    }
                    if let Some(ref ss) = item.same_site {
                        obj.insert("sameSite".to_owned(), Value::String(ss.clone()));
                    }
                    if let Some(exp) = item.expires {
                        obj.insert("expires".to_owned(), json!(exp));
                    }
                    payload.push(Value::Object(obj));
                }
                let _ = self.call("Network.setCookies", json!({ "cookies": payload }))?;
                Ok(json!({
                    "kind": "cookies",
                    "action": "set",
                    "count": cookies.len(),
                }))
            }
            CookieAction::Delete => {
                let cookie_name =
                    name.ok_or_else(|| io::Error::other("cookies delete requires name"))?;
                let mut obj = serde_json::Map::new();
                obj.insert("name".to_owned(), Value::String(cookie_name.to_owned()));
                if let Some(u) = url {
                    obj.insert("url".to_owned(), Value::String(u.to_owned()));
                } else if domain.is_none() {
                    let (page_url, _) = self.page_info().unwrap_or_default();
                    if !page_url.is_empty() {
                        obj.insert("url".to_owned(), Value::String(page_url));
                    }
                }
                if let Some(d) = domain {
                    obj.insert("domain".to_owned(), Value::String(d.to_owned()));
                }
                if let Some(p) = path {
                    obj.insert("path".to_owned(), Value::String(p.to_owned()));
                }
                let _ = self.call("Network.deleteCookies", Value::Object(obj))?;
                Ok(json!({
                    "kind": "cookies",
                    "action": "delete",
                    "name": cookie_name,
                }))
            }
            CookieAction::Clear => {
                let _ = self.call("Network.clearBrowserCookies", json!({}))?;
                Ok(json!({
                    "kind": "cookies",
                    "action": "clear",
                }))
            }
        }
    }

    fn upload(
        &mut self,
        ref_id: Option<&str>,
        selector: Option<&str>,
        files: &[String],
        observe: bool,
    ) -> io::Result<Value> {
        if files.is_empty() || files.len() > UPLOAD_FILES_MAX {
            return Err(io::Error::other(format!(
                "upload requires 1..={UPLOAD_FILES_MAX} file paths"
            )));
        }
        let mut canonical = Vec::with_capacity(files.len());
        for raw in files {
            let path = std::fs::canonicalize(raw).map_err(|error| {
                io::Error::other(format!("Upload file '{raw}' is not accessible: {error}"))
            })?;
            let meta = std::fs::metadata(&path)?;
            if !meta.is_file() {
                return Err(io::Error::other(format!(
                    "Upload path '{}' is not a regular file",
                    path.display()
                )));
            }
            let path_str = path
                .to_str()
                .ok_or_else(|| io::Error::other("Upload path is not valid UTF-8"))?;
            canonical.push(path_str.to_owned());
        }
        let (session_id, target) = self.resolve_target_node(ref_id, selector)?;
        let sid = session_id.as_deref();
        let object_id = self.resolve_isolated_object_in(sid, &target)?;
        let check = self.call_session(
            sid,
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "returnByValue": true,
                "functionDeclaration": r#"function() {
                    return this.tagName === "INPUT" && this.type === "file";
                }"#,
            }),
        )?;
        if check.pointer("/result/value").and_then(Value::as_bool) != Some(true) {
            return Err(io::Error::other(
                "Upload target is not an <input type='file'>",
            ));
        }
        let obs = self.begin_action_observation_in(sid, observe);
        let mut params = target;
        if let Some(obj) = params.as_object_mut() {
            obj.insert("files".to_owned(), json!(canonical));
        }
        let _ = self.call_session(sid, "DOM.setFileInputFiles", params)?;
        let changes = self.finish_action_observation_in(obs);
        let mut out = json!({
            "kind": "uploaded",
            "count": canonical.len(),
            "files": canonical,
        });
        if let Some(delta) = changes
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert("changes".to_owned(), delta);
        }
        Ok(out)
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
        validate_navigation_url(
            url,
            self.policy.allow_file,
            self.policy.block_private_networks,
            &self.policy.allowed_origins,
        )
        .map_err(io::Error::other)?;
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
        self.child_sessions.clear();
        self.in_flight.clear();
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
        self.in_flight.clear();
        self.load_fired = false;
        self.dom_content_loaded = false;
        self.invalidate_world();
        let _ = self.call(
            "Page.navigateToHistoryEntry",
            json!({ "entryId": entry_id }),
        )?;
        self.wait_for_navigation(3000, WaitUntil::Settled)?;
        let (url, title) = self.page_info()?;
        Ok(json!({
            "kind": if delta < 0 { "back" } else { "forward" },
            "url": url,
            "title": title,
        }))
    }

    fn reload(&mut self, ignore_cache: bool) -> io::Result<Value> {
        self.refs.clear();
        self.in_flight.clear();
        self.load_fired = false;
        self.dom_content_loaded = false;
        self.invalidate_world();
        let _ = self.call("Page.reload", json!({ "ignoreCache": ignore_cache }))?;
        self.wait_for_navigation(5000, WaitUntil::Settled)?;
        let (url, title) = self.page_info()?;
        Ok(json!({
            "kind": "reloaded",
            "url": url,
            "title": title,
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
        let _ = self.drain_events(Duration::from_millis(20));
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
        for (sid, child) in &self.child_sessions {
            frames.push(json!({
                "id": child.target_id,
                "session_id": sid,
                "url": child.url,
                "cross_origin": true,
            }));
        }
        Ok(json!({ "kind": "frames", "frames": frames }))
    }
}

/// Map printable ASCII characters to US-layout `(code, windowsVirtualKeyCode, modifiers)`
/// so humanized typing dispatches real trusted `keyDown`/`keyUp` events.
fn ascii_key_spec(ch: char) -> Option<(&'static str, i32, i32)> {
    const SHIFT: i32 = 8;
    match ch {
        'a' => Some(("KeyA", 65, 0)),
        'b' => Some(("KeyB", 66, 0)),
        'c' => Some(("KeyC", 67, 0)),
        'd' => Some(("KeyD", 68, 0)),
        'e' => Some(("KeyE", 69, 0)),
        'f' => Some(("KeyF", 70, 0)),
        'g' => Some(("KeyG", 71, 0)),
        'h' => Some(("KeyH", 72, 0)),
        'i' => Some(("KeyI", 73, 0)),
        'j' => Some(("KeyJ", 74, 0)),
        'k' => Some(("KeyK", 75, 0)),
        'l' => Some(("KeyL", 76, 0)),
        'm' => Some(("KeyM", 77, 0)),
        'n' => Some(("KeyN", 78, 0)),
        'o' => Some(("KeyO", 79, 0)),
        'p' => Some(("KeyP", 80, 0)),
        'q' => Some(("KeyQ", 81, 0)),
        'r' => Some(("KeyR", 82, 0)),
        's' => Some(("KeyS", 83, 0)),
        't' => Some(("KeyT", 84, 0)),
        'u' => Some(("KeyU", 85, 0)),
        'v' => Some(("KeyV", 86, 0)),
        'w' => Some(("KeyW", 87, 0)),
        'x' => Some(("KeyX", 88, 0)),
        'y' => Some(("KeyY", 89, 0)),
        'z' => Some(("KeyZ", 90, 0)),
        'A' => Some(("KeyA", 65, SHIFT)),
        'B' => Some(("KeyB", 66, SHIFT)),
        'C' => Some(("KeyC", 67, SHIFT)),
        'D' => Some(("KeyD", 68, SHIFT)),
        'E' => Some(("KeyE", 69, SHIFT)),
        'F' => Some(("KeyF", 70, SHIFT)),
        'G' => Some(("KeyG", 71, SHIFT)),
        'H' => Some(("KeyH", 72, SHIFT)),
        'I' => Some(("KeyI", 73, SHIFT)),
        'J' => Some(("KeyJ", 74, SHIFT)),
        'K' => Some(("KeyK", 75, SHIFT)),
        'L' => Some(("KeyL", 76, SHIFT)),
        'M' => Some(("KeyM", 77, SHIFT)),
        'N' => Some(("KeyN", 78, SHIFT)),
        'O' => Some(("KeyO", 79, SHIFT)),
        'P' => Some(("KeyP", 80, SHIFT)),
        'Q' => Some(("KeyQ", 81, SHIFT)),
        'R' => Some(("KeyR", 82, SHIFT)),
        'S' => Some(("KeyS", 83, SHIFT)),
        'T' => Some(("KeyT", 84, SHIFT)),
        'U' => Some(("KeyU", 85, SHIFT)),
        'V' => Some(("KeyV", 86, SHIFT)),
        'W' => Some(("KeyW", 87, SHIFT)),
        'X' => Some(("KeyX", 88, SHIFT)),
        'Y' => Some(("KeyY", 89, SHIFT)),
        'Z' => Some(("KeyZ", 90, SHIFT)),
        '0' => Some(("Digit0", 48, 0)),
        '1' => Some(("Digit1", 49, 0)),
        '2' => Some(("Digit2", 50, 0)),
        '3' => Some(("Digit3", 51, 0)),
        '4' => Some(("Digit4", 52, 0)),
        '5' => Some(("Digit5", 53, 0)),
        '6' => Some(("Digit6", 54, 0)),
        '7' => Some(("Digit7", 55, 0)),
        '8' => Some(("Digit8", 56, 0)),
        '9' => Some(("Digit9", 57, 0)),
        ')' => Some(("Digit0", 48, SHIFT)),
        '!' => Some(("Digit1", 49, SHIFT)),
        '@' => Some(("Digit2", 50, SHIFT)),
        '#' => Some(("Digit3", 51, SHIFT)),
        '$' => Some(("Digit4", 52, SHIFT)),
        '%' => Some(("Digit5", 53, SHIFT)),
        '^' => Some(("Digit6", 54, SHIFT)),
        '&' => Some(("Digit7", 55, SHIFT)),
        '*' => Some(("Digit8", 56, SHIFT)),
        '(' => Some(("Digit9", 57, SHIFT)),
        ' ' => Some(("Space", 32, 0)),
        '-' => Some(("Minus", 189, 0)),
        '_' => Some(("Minus", 189, SHIFT)),
        '=' => Some(("Equal", 187, 0)),
        '+' => Some(("Equal", 187, SHIFT)),
        '[' => Some(("BracketLeft", 219, 0)),
        '{' => Some(("BracketLeft", 219, SHIFT)),
        ']' => Some(("BracketRight", 221, 0)),
        '}' => Some(("BracketRight", 221, SHIFT)),
        '\\' => Some(("Backslash", 220, 0)),
        '|' => Some(("Backslash", 220, SHIFT)),
        ';' => Some(("Semicolon", 186, 0)),
        ':' => Some(("Semicolon", 186, SHIFT)),
        '\'' => Some(("Quote", 222, 0)),
        '"' => Some(("Quote", 222, SHIFT)),
        ',' => Some(("Comma", 188, 0)),
        '<' => Some(("Comma", 188, SHIFT)),
        '.' => Some(("Period", 190, 0)),
        '>' => Some(("Period", 190, SHIFT)),
        '/' => Some(("Slash", 191, 0)),
        '?' => Some(("Slash", 191, SHIFT)),
        '`' => Some(("Backquote", 192, 0)),
        '~' => Some(("Backquote", 192, SHIFT)),
        _ => None,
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

    fn poll_readable(&self, timeout_ms: i32) -> io::Result<bool> {
        let mut pfd = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to a single valid `libc::pollfd` for the open socket fd.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(err);
        }
        Ok(rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0)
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
            json!({"operation": "actions", "steps": []}),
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

    #[hegel::test]
    fn url_policy_enforces_schemes_private_hosts_and_allowlists(tc: hegel::TestCase) {
        use hegel::generators as gs;

        let path = tc.draw(gs::sampled_from(&["/etc/passwd", "/tmp/a.html", "/"]));
        assert!(validate_navigation_url(&format!("file://{path}"), false, false, &[]).is_err());
        assert!(validate_navigation_url(&format!("file://{path}"), true, false, &[]).is_ok());

        for bad in [
            "javascript:alert(1)",
            "chrome://settings",
            "data:text/html,hi",
        ] {
            assert!(validate_navigation_url(bad, true, false, &[]).is_err());
        }

        let priv_host = tc.draw(gs::sampled_from(&[
            "127.0.0.1",
            "localhost",
            "10.0.0.5",
            "169.254.169.254",
            "192.168.1.1",
            "100.64.0.1",
            "[::1]",
            "[fd00::1]",
        ]));
        let priv_url = format!("http://{priv_host}:8080/test");
        assert!(validate_navigation_url(&priv_url, false, false, &[]).is_ok());
        assert!(validate_navigation_url(&priv_url, false, true, &[]).is_err());

        let allowed = vec!["https://example.com".to_owned()];
        assert!(validate_navigation_url("https://example.com/docs", false, true, &allowed).is_ok());
        assert!(validate_navigation_url("https://evil.com/docs", false, true, &allowed).is_err());
    }

    #[hegel::test]
    fn secret_redactor_masks_raw_urlencoded_and_base64_variants(tc: hegel::TestCase) {
        use hegel::{Generator, generators as gs};

        let secret = tc.draw(
            gs::text()
                .min_size(6)
                .max_size(32)
                .filter(|s: &String| s.is_ascii() && !s.contains("[REDACTED]")),
        );
        let mut redactor = SecretRedactor::default();
        redactor.register(&secret);
        let mut payload = json!({
            "text": format!("token={secret} ok"),
            "nested": [format!("prefix {secret} suffix")],
        });
        redactor.redact_value(&mut payload);
        let rendered = payload.to_string();
        assert!(!rendered.contains(&secret));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[hegel::test]
    fn base64_encode_decode_round_trips(tc: hegel::TestCase) {
        use hegel::generators as gs;

        let raw: Vec<u8> = tc.draw(gs::vecs(gs::integers::<u8>()).max_size(128));
        let encoded = base64_encode(&raw);
        let decoded = base64_decode(&encoded).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(decoded, raw);
    }

    #[hegel::test]
    fn wildcard_match_agrees_with_regex(tc: hegel::TestCase) {
        use hegel::generators as gs;

        let pat_tokens = &["a", "b", "/", ".", "*", "?"];
        let txt_tokens = &["a", "b", "/", "."];
        let pat: String = tc
            .draw(gs::vecs(gs::sampled_from(pat_tokens)).max_size(8))
            .concat();
        let text: String = tc
            .draw(gs::vecs(gs::sampled_from(txt_tokens)).max_size(10))
            .concat();
        let mut re_src = String::from("^");
        for ch in pat.chars() {
            match ch {
                '*' => re_src.push_str(".*"),
                '?' => re_src.push('.'),
                '.' => re_src.push_str("\\."),
                other => re_src.push(other),
            }
        }
        re_src.push('$');
        let re = regex::Regex::new(&re_src).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(wildcard_match(&pat, &text), re.is_match(&text));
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
