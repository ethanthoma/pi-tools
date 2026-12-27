use serde_json::Value;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::process::Command;

const SAFE_ENV_EXACT: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "TMPDIR",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "DBUS_SESSION_BUS_ADDRESS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NIX_SSL_CERT_FILE",
    "FONTCONFIG_FILE",
    "FONTCONFIG_PATH",
];

const SAFE_ENV_PREFIXES: &[&str] = &["XDG_", "QT_", "GTK_", "GDK_"];

/// Scrub inherited environment variables before spawning Chromium so API keys
/// or credentials exported in the parent shell never leak into browser child processes.
pub(crate) fn apply_scrubbed_env(command: &mut Command) {
    command.env_clear();
    for (key, value) in std::env::vars_os() {
        let Some(name) = key.to_str() else {
            continue;
        };
        if SAFE_ENV_EXACT.contains(&name)
            || SAFE_ENV_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        {
            command.env(&key, &value);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedUrl<'a> {
    pub scheme: &'a str,
    pub host: &'a str,
    pub origin: String,
}

pub(crate) fn parse_url_parts(raw: &str) -> Result<ParsedUrl<'_>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL must not be empty".to_owned());
    }
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return Ok(ParsedUrl {
            scheme: "about",
            host: "",
            origin: "about:blank".to_owned(),
        });
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(format!("Unsupported or malformed URL scheme: {trimmed}"));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let host = if let Some(after_open) = host_port.strip_prefix('[') {
        after_open
            .split_once(']')
            .map(|(h, _)| h)
            .ok_or_else(|| format!("Malformed IPv6 host in URL: {trimmed}"))?
    } else {
        host_port.rsplit_once(':').map_or(host_port, |(h, _)| h)
    };
    let origin = format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        host_port.to_ascii_lowercase()
    );
    Ok(ParsedUrl {
        scheme,
        host,
        origin,
    })
}

fn is_private_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || (a == 100 && (64..=127).contains(&b))
}

fn is_private_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_private_ipv4(v4);
    }
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (seg0 & 0xfe00) == 0xfc00
        || (seg0 & 0xffc0) == 0xfe80
}

pub(crate) fn is_private_host(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return true;
    }
    if let Ok(ip) = lower.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => is_private_ipv4(v4),
            IpAddr::V6(v6) => is_private_ipv6(v6),
        };
    }
    false
}

/// Validate navigation URL against scheme, private-network, and origin allowlist policies.
pub(crate) fn validate_navigation_url(
    url: &str,
    allow_file: bool,
    block_private_networks: bool,
    allowed_origins: &[String],
) -> Result<(), String> {
    let parsed = parse_url_parts(url)?;
    let scheme = parsed.scheme.to_ascii_lowercase();
    match scheme.as_str() {
        "about" => return Ok(()),
        "http" | "https" => {
            if parsed.host.is_empty() {
                return Err(format!("URL is missing host: {url}"));
            }
        }
        "file" => {
            if !allow_file {
                return Err(
                    "Blocked file:// navigation (pass allow_file: true on navigate to opt in)"
                        .to_owned(),
                );
            }
            return Ok(());
        }
        _ => {
            return Err(format!(
                "Blocked URL scheme '{scheme}:' (only http:// and https:// are allowed by default)"
            ));
        }
    }
    if block_private_networks && is_private_host(parsed.host) {
        return Err(format!(
            "Blocked private/loopback host '{}' (block_private_networks is enabled)",
            parsed.host
        ));
    }
    if !allowed_origins.is_empty() {
        let normalized_origin = parsed.origin;
        let permitted = allowed_origins.iter().any(|entry| {
            let candidate = entry.trim().trim_end_matches('/').to_ascii_lowercase();
            candidate == normalized_origin
                || candidate == parsed.host.to_ascii_lowercase()
                || parse_url_parts(&candidate)
                    .map(|p| p.origin == normalized_origin)
                    .unwrap_or(false)
        });
        if !permitted {
            return Err(format!(
                "Blocked origin '{}' (not in allowed_origins)",
                normalized_origin
            ));
        }
    }
    Ok(())
}

/// Redacts registered secret values (raw, URL-encoded, and base64 forms) from all
/// tool outputs so env-injected credentials do not leak back into model context.
#[derive(Default)]
pub(crate) struct SecretRedactor {
    needles: Vec<String>,
}

impl SecretRedactor {
    pub(crate) fn register(&mut self, secret: &str) {
        if secret.len() < 3 {
            return;
        }
        self.push_unique(secret.to_owned());
        self.push_unique(percent_encode(secret));
        self.push_unique(base64_encode(secret.as_bytes()));
    }

    fn push_unique(&mut self, value: String) {
        if value.len() >= 3 && !self.needles.contains(&value) {
            self.needles.push(value);
            self.needles
                .sort_by_key(|item| std::cmp::Reverse(item.len()));
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.needles.is_empty()
    }

    pub(crate) fn redact_str(&self, input: &str) -> String {
        if self.needles.is_empty() || input.is_empty() {
            return input.to_owned();
        }
        let mut out = input.to_owned();
        for needle in &self.needles {
            if out.contains(needle.as_str()) {
                out = out.replace(needle.as_str(), "[REDACTED]");
            }
        }
        out
    }

    pub(crate) fn redact_value(&self, value: &mut Value) {
        if self.needles.is_empty() {
            return;
        }
        match value {
            Value::String(text) => {
                let redacted = self.redact_str(text);
                if redacted != *text {
                    *text = redacted;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.redact_value(item);
                }
            }
            Value::Object(map) => {
                for val in map.values_mut() {
                    self.redact_value(val);
                }
            }
            _ => {}
        }
    }
}

fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub(crate) fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0_u32;
    let mut bits = 0_u32;
    for byte in input.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            break;
        }
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("Invalid base64 byte: 0x{byte:02x}")),
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

/// Iterative `*` and `?` wildcard matcher for CDP `Fetch` URL patterns.
pub(crate) fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0_usize, 0_usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0_usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// Pure helper library injected on demand inside the isolated CDP world.
/// Never touches the page's main-world globals.
pub(crate) const ISOLATED_LIB_JS: &str = r##"(() => {
  if (globalThis.__piBrowserLib) return true;

  const SKIP_TAGS = new Set([
    "SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE", "SVG", "MATH", "HEAD", "META", "LINK"
  ]);
  const BLOCK_TAGS = new Set([
    "ADDRESS", "ARTICLE", "ASIDE", "BLOCKQUOTE", "DD", "DETAILS", "DIALOG", "DIV", "DL", "DT",
    "FIELDSET", "FIGCAPTION", "FIGURE", "FOOTER", "FORM", "H1", "H2", "H3", "H4", "H5", "H6",
    "HEADER", "HGROUP", "HR", "LI", "MAIN", "NAV", "OL", "P", "PRE", "SECTION", "SUMMARY",
    "TABLE", "TR", "UL"
  ]);
  const CHROME_TAGS = new Set(["NAV", "HEADER", "FOOTER", "ASIDE"]);
  const CHROME_HINT = /\b(nav|navbar|sidebar|side-bar|footer|header|breadcrumb|cookie|consent|banner|modal|popup|menu|toc|advert|promo|share|social)\b/i;
  const MAIN_HINT = /\b(main|content|article|post|entry|story|body-text|markdown|prose|doc|docs|readme)\b/i;

  function isHidden(el) {
    if (!el || el.nodeType !== 1) return false;
    if (SKIP_TAGS.has(el.tagName)) return true;
    if (el.hidden || el.getAttribute("aria-hidden") === "true" || el.hasAttribute("inert")) {
      return true;
    }
    const win = el.ownerDocument && el.ownerDocument.defaultView;
    if (!win) return false;
    const style = win.getComputedStyle(el);
    if (!style) return false;
    if (style.display === "none" || style.visibility === "hidden" || style.visibility === "collapse") {
      return true;
    }
    return false;
  }

  function resolveUrl(href, doc) {
    if (!href) return "";
    try {
      return new URL(href, (doc && doc.baseURI) || location.href).href;
    } catch {
      return href;
    }
  }

  function cleanInline(text) {
    return String(text || "").replace(/[ \t\r\n]+/g, " ");
  }

  function collapseBlankLines(text) {
    return String(text || "")
      .replace(/[ \t]+\n/g, "\n")
      .replace(/\n{3,}/g, "\n\n")
      .trim();
  }

  function isLayoutTable(table) {
    const role = (table.getAttribute("role") || "").toLowerCase();
    if (role === "presentation" || role === "none") return true;
    const rows = Array.from(table.rows || []);
    if (rows.length === 0) return true;
    const hasHeader = table.querySelector("th, thead, caption") !== null;
    if (hasHeader) return false;
    let maxCols = 0;
    let nestedTables = 0;
    for (const row of rows) {
      let cols = 0;
      for (const cell of row.cells) {
        cols += Math.max(1, Number(cell.colSpan) || 1);
        if (cell.querySelector("table")) nestedTables++;
      }
      if (cols > maxCols) maxCols = cols;
    }
    if (nestedTables > 0) return true;
    if (rows.length === 1 && maxCols <= 2) return true;
    return maxCols < 2;
  }

  function extractTableMatrix(table, maxCells = 4096) {
    const rows = Array.from(table.rows || []);
    const grid = [];
    let cellsVisited = 0;
    for (let r = 0; r < rows.length; r++) {
      if (!grid[r]) grid[r] = [];
      let col = 0;
      for (const cell of rows[r].cells) {
        while (grid[r][col] !== undefined) col++;
        const rs = Math.min(Math.max(1, Number(cell.rowSpan) || 1), 32);
        const cs = Math.min(Math.max(1, Number(cell.colSpan) || 1), 32);
        const text = cleanInline(nodeToText(cell)).trim();
        for (let dr = 0; dr < rs; dr++) {
          if (!grid[r + dr]) grid[r + dr] = [];
          for (let dc = 0; dc < cs; dc++) {
            if (++cellsVisited > maxCells) return grid;
            grid[r + dr][col + dc] = dc === 0 ? text : "";
          }
        }
        col += cs;
      }
    }
    let width = 0;
    for (const row of grid) {
      if (row && row.length > width) width = row.length;
    }
    return grid.map((row) => {
      const out = [];
      for (let c = 0; c < width; c++) out.push(row[c] ?? "");
      return out;
    });
  }

  function formatGfmTable(matrix) {
    if (!matrix.length || !matrix[0].length) return "";
    const esc = (s) => String(s || "").replace(/\|/g, "\\|").replace(/\n/g, " ").trim();
    const lines = [];
    lines.push("| " + matrix[0].map(esc).join(" | ") + " |");
    lines.push("| " + matrix[0].map(() => "---").join(" | ") + " |");
    for (let i = 1; i < matrix.length; i++) {
      lines.push("| " + matrix[i].map(esc).join(" | ") + " |");
    }
    return lines.join("\n");
  }

  function nodeToText(root) {
    if (!root) return "";
    const out = [];
    function walk(node) {
      if (!node) return;
      if (node.nodeType === 3) {
        out.push(node.nodeValue || "");
        return;
      }
      if (node.nodeType !== 1) return;
      if (isHidden(node)) return;
      const tag = node.tagName;
      if (tag === "BR") {
        out.push("\n");
        return;
      }
      const block = BLOCK_TAGS.has(tag);
      if (block) out.push("\n");
      for (const child of node.childNodes) walk(child);
      if (block) out.push("\n");
    }
    walk(root);
    return collapseBlankLines(out.join("").replace(/[ \t]+/g, " "));
  }

  function nodeToMarkdown(root, opts = {}) {
    if (!root) return "";
    const doc = root.ownerDocument || document;
    const includeLinks = opts.links !== false;
    const includeImages = opts.images === true;

    function renderChildren(el, listDepth, inPre) {
      let buf = "";
      for (const child of el.childNodes) {
        buf += renderNode(child, listDepth, inPre);
      }
      return buf;
    }

    function renderNode(node, listDepth, inPre) {
      if (!node) return "";
      if (node.nodeType === 3) {
        const val = node.nodeValue || "";
        return inPre ? val : cleanInline(val);
      }
      if (node.nodeType !== 1) return "";
      if (isHidden(node)) return "";
      const tag = node.tagName;

      if (tag === "BR") return inPre ? "\n" : "  \n";
      if (tag === "HR") return "\n\n---\n\n";

      if (/^H[1-6]$/.test(tag)) {
        const level = Number(tag[1]);
        const text = collapseBlankLines(renderChildren(node, listDepth, false)).replace(/\n+/g, " ");
        if (!text) return "";
        return "\n\n" + "#".repeat(level) + " " + text + "\n\n";
      }

      if (tag === "PRE") {
        const codeEl = node.querySelector("code");
        const className = (codeEl && codeEl.className) || node.className || "";
        const langMatch = String(className).match(/(?:language-|lang-)([a-zA-Z0-9_+-]+)/);
        const lang = langMatch ? langMatch[1] : "";
        const raw = (codeEl ? codeEl.textContent : node.textContent) || "";
        const body = raw.replace(/^\n+|\n+$/g, "");
        return "\n\n```" + lang + "\n" + body + "\n```\n\n";
      }

      if (tag === "CODE") {
        if (inPre) return node.textContent || "";
        const text = (node.textContent || "").replace(/\n+/g, " ").trim();
        if (!text) return "";
        const tick = text.includes("`") ? "``" : "`";
        return tick + (text.startsWith("`") || text.endsWith("`") ? " " + text + " " : text) + tick;
      }

      if (tag === "A") {
        const text = collapseBlankLines(renderChildren(node, listDepth, false)).replace(/\n+/g, " ");
        const href = node.getAttribute("href");
        if (!includeLinks || !href || href.startsWith("javascript:")) return text;
        const abs = resolveUrl(href, doc);
        if (!text) return abs;
        return "[" + text + "](" + abs + ")";
      }

      if (tag === "IMG") {
        if (!includeImages) return "";
        const alt = (node.getAttribute("alt") || "").trim();
        const src = resolveUrl(node.getAttribute("src") || "", doc);
        return src ? "![" + alt + "](" + src + ")" : "";
      }

      if (tag === "STRONG" || tag === "B") {
        const inner = renderChildren(node, listDepth, false).trim();
        return inner ? "**" + inner + "**" : "";
      }
      if (tag === "EM" || tag === "I") {
        const inner = renderChildren(node, listDepth, false).trim();
        return inner ? "*" + inner + "*" : "";
      }
      if (tag === "DEL" || tag === "S") {
        const inner = renderChildren(node, listDepth, false).trim();
        return inner ? "~~" + inner + "~~" : "";
      }

      if (tag === "BLOCKQUOTE") {
        const inner = collapseBlankLines(renderChildren(node, listDepth, false));
        if (!inner) return "";
        return "\n\n" + inner.split("\n").map((l) => "> " + l).join("\n") + "\n\n";
      }

      if (tag === "UL" || tag === "OL") {
        let index = Number(node.getAttribute("start")) || 1;
        const indent = "  ".repeat(listDepth);
        const items = [];
        for (const child of node.children) {
          if (child.tagName !== "LI" || isHidden(child)) continue;
          const marker = tag === "OL" ? `${index++}. ` : "- ";
          const inner = collapseBlankLines(renderChildren(child, listDepth + 1, false));
          if (!inner) continue;
          const indented = inner
            .split("\n")
            .map((line, i) => (i === 0 ? indent + marker + line : indent + "  " + line))
            .join("\n");
          items.push(indented);
        }
        return items.length ? "\n\n" + items.join("\n") + "\n\n" : "";
      }

      if (tag === "TABLE") {
        if (isLayoutTable(node)) {
          return "\n\n" + renderChildren(node, listDepth, false) + "\n\n";
        }
        const gfm = formatGfmTable(extractTableMatrix(node));
        return gfm ? "\n\n" + gfm + "\n\n" : "";
      }

      if (tag === "P" || tag === "DIV" || tag === "SECTION" || tag === "ARTICLE" || tag === "MAIN" || tag === "HEADER" || tag === "FOOTER" || tag === "ASIDE" || tag === "NAV" || tag === "FIGCAPTION" || tag === "SUMMARY") {
        const inner = renderChildren(node, listDepth, false);
        return inner.trim() ? "\n\n" + inner.trim() + "\n\n" : "";
      }

      return renderChildren(node, listDepth, inPre);
    }

    return collapseBlankLines(renderNode(root, 0, false));
  }

  function pickMainRoot(doc) {
    const body = doc && doc.body;
    if (!body) return null;
    const totalTextLen = (body.innerText || "").trim().length;
    if (totalTextLen < 400) return body;

    const candidates = new Set();
    for (const el of body.querySelectorAll("main, article, [role='main'], section, div")) {
      if (isHidden(el) || el === body) continue;
      if (CHROME_TAGS.has(el.tagName)) continue;
      const role = (el.getAttribute("role") || "").toLowerCase();
      if (role === "navigation" || role === "banner" || role === "contentinfo" || role === "complementary") {
        continue;
      }
      candidates.add(el);
    }

    let best = null;
    let bestScore = 0;
    for (const el of candidates) {
      const text = (el.innerText || "").trim();
      if (text.length < 180) continue;
      let linkLen = 0;
      for (const a of el.querySelectorAll("a")) {
        linkLen += (a.innerText || "").trim().length;
      }
      const linkDensity = text.length > 0 ? linkLen / text.length : 1;
      if (linkDensity > 0.65) continue;

      const paragraphs = el.querySelectorAll("p, pre, li, h1, h2, h3").length;
      let score = text.length * (1 - linkDensity * 0.7) + paragraphs * 35;

      const tag = el.tagName;
      const role = (el.getAttribute("role") || "").toLowerCase();
      const ident = `${el.id || ""} ${typeof el.className === "string" ? el.className : ""}`;

      if (tag === "MAIN" || role === "main") score *= 1.65;
      else if (tag === "ARTICLE") score *= 1.5;
      else if (MAIN_HINT.test(ident)) score *= 1.25;
      else if (CHROME_HINT.test(ident)) score *= 0.35;

      // Penalize wrappers that basically wrap the entire page including nav/footer.
      const ratio = text.length / totalTextLen;
      if (ratio > 0.92 && tag !== "MAIN" && tag !== "ARTICLE" && role !== "main") {
        score *= 0.6;
      }

      if (score > bestScore) {
        bestScore = score;
        best = el;
      }
    }
    if (!best) return body;
    const bestLen = (best.innerText || "").trim().length;
    if (bestLen < Math.min(200, totalTextLen * 0.15)) return body;
    return best;
  }

  function collectDocument(doc, opts) {
    const root = opts.main_only ? pickMainRoot(doc) : (doc && doc.body);
    let out = opts.format === "text"
      ? nodeToText(root)
      : nodeToMarkdown(root, { links: true, images: opts.include_images });
    if (doc) {
      for (const frame of doc.querySelectorAll("iframe")) {
        try {
          if (frame.contentDocument && frame.contentDocument.body && !isHidden(frame)) {
            const sub = collectDocument(frame.contentDocument, { ...opts, main_only: false });
            if (sub) {
              out += `\n\n[iframe ${frame.src || frame.name || ""}]\n${sub}`;
            }
          }
        } catch {}
      }
    }
    return collapseBlankLines(out);
  }

  function extractSpec(spec) {
    if (!spec || typeof spec !== "object" || Array.isArray(spec)) return null;
    const MAX_DEPTH = 24;
    const MAX_VISITS = 100000;
    let visits = 0;

    function queryNodes(base, selector, all) {
      if (!selector || selector === ":scope") return [base];
      try {
        if (all) return Array.from(base.querySelectorAll(selector));
        const one = base.querySelector(selector);
        return one ? [one] : [];
      } catch {
        return [];
      }
    }

    function applyRegex(str, def) {
      if (typeof def.regex !== "string" || !def.regex) return str;
      try {
        if (typeof def.replace === "string") {
          return str.replace(new RegExp(def.regex, "g"), def.replace);
        }
        const m = str.match(new RegExp(def.regex));
        if (!m) return null;
        const group = typeof def.group === "number" ? def.group : 0;
        return m[group] !== undefined ? m[group] : null;
      } catch {
        return null;
      }
    }

    function readLeaf(node, def) {
      if (!node) return null;
      let val = null;
      if (typeof def.attr === "string") {
        val = node.getAttribute ? node.getAttribute(def.attr) : null;
        if (val !== null && def.absolute) {
          val = resolveUrl(val, node.ownerDocument || document);
        }
      } else {
        const kind = def.type || "text";
        if (kind === "html") val = node.innerHTML ?? "";
        else if (kind === "outer_html") val = node.outerHTML ?? "";
        else if (kind === "markdown") val = nodeToMarkdown(node, { links: true, images: true });
        else val = nodeToText(node);
      }
      if (val === null) return null;
      val = applyRegex(String(val), def);
      if (val === null) return null;
      if (def.type === "number") {
        const num = Number(String(val).trim());
        return Number.isFinite(num) ? num : null;
      }
      return val;
    }

    function evalDef(base, def, depth) {
      if (depth > MAX_DEPTH || ++visits > MAX_VISITS) return null;
      if (typeof def === "string") {
        const nodes = queryNodes(base, def, false);
        return nodes.length ? nodeToText(nodes[0]) : null;
      }
      if (!def || typeof def !== "object" || Array.isArray(def)) return null;
      const all = Boolean(def.all || def.list);
      const nodes = queryNodes(base, def.selector, all);
      if (all) {
        const out = [];
        for (const n of nodes) {
          if (++visits > MAX_VISITS) break;
          if (def.fields && typeof def.fields === "object") {
            out.push(evalObject(n, def.fields, depth + 1));
          } else {
            out.push(readLeaf(n, def));
          }
        }
        return out;
      }
      if (!nodes.length) return null;
      if (def.fields && typeof def.fields === "object") {
        return evalObject(nodes[0], def.fields, depth + 1);
      }
      return readLeaf(nodes[0], def);
    }

    function evalObject(base, obj, depth) {
      const out = {};
      for (const [key, def] of Object.entries(obj)) {
        out[key] = evalDef(base, def, depth);
      }
      return out;
    }

    return evalObject(document, spec, 0);
  }

  function extractLinks(limit = 500) {
    const seen = new Set();
    const out = [];
    const pageOrigin = location.origin;
    for (const a of document.querySelectorAll("a[href]")) {
      if (isHidden(a)) continue;
      const raw = (a.getAttribute("href") || "").trim();
      if (!raw || raw.startsWith("javascript:") || raw.startsWith("#")) continue;
      const url = resolveUrl(raw, document);
      if (seen.has(url)) continue;
      seen.add(url);
      let internal = false;
      try {
        internal = new URL(url).origin === pageOrigin;
      } catch {}
      out.push({
        url,
        text: cleanInline(nodeToText(a)).trim(),
        rel: (a.getAttribute("rel") || "").trim(),
        internal,
      });
      if (out.length >= limit) break;
    }
    return out;
  }

  function extractTables(limit = 50) {
    const out = [];
    for (const table of document.querySelectorAll("table")) {
      if (isHidden(table) || isLayoutTable(table)) continue;
      const rows = extractTableMatrix(table);
      if (rows.length > 0) {
        out.push(rows);
        if (out.length >= limit) break;
      }
    }
    return out;
  }

  function extractMetadata() {
    const meta = (selector) => {
      const el = document.querySelector(selector);
      return el ? (el.getAttribute("content") || "").trim() : "";
    };
    const openGraph = {};
    const twitter = {};
    for (const el of document.querySelectorAll("meta[property], meta[name]")) {
      const key = (el.getAttribute("property") || el.getAttribute("name") || "").trim();
      const val = (el.getAttribute("content") || "").trim();
      if (!key || !val) continue;
      if (key.startsWith("og:")) {
        const k = key.slice(3);
        (openGraph[k] = openGraph[k] || []).push(val);
      } else if (key.startsWith("twitter:")) {
        const k = key.slice(8);
        (twitter[k] = twitter[k] || []).push(val);
      }
    }
    const jsonLd = [];
    for (const script of document.querySelectorAll("script[type='application/ld+json']")) {
      try {
        jsonLd.push(JSON.parse(script.textContent || ""));
      } catch {}
    }
    const canonicalEl = document.querySelector("link[rel='canonical']");
    return {
      url: location.href,
      title: document.title || "",
      description: meta("meta[name='description']"),
      canonical: canonicalEl ? resolveUrl(canonicalEl.getAttribute("href") || "", document) : "",
      language: (document.documentElement && document.documentElement.lang) || "",
      author: meta("meta[name='author']"),
      published: meta("meta[property='article:published_time']") || meta("meta[name='date']"),
      modified: meta("meta[property='article:modified_time']"),
      robots: meta("meta[name='robots']"),
      open_graph: openGraph,
      twitter,
      json_ld: jsonLd,
    };
  }

  function describeEl(el) {
    if (!el || el.nodeType !== 1) return "";
    let s = el.tagName.toLowerCase();
    if (el.id) s += "#" + el.id;
    const cls = typeof el.className === "string"
      ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 3).join(".")
      : "";
    if (cls) s += "." + cls;
    const text = cleanInline(el.textContent || "").trim().slice(0, 60);
    return text ? `${s} "${text}"` : s;
  }

  function beginObserve() {
    if (globalThis.__piObs) {
      try { globalThis.__piObs.disconnect(); } catch {}
    }
    const records = [];
    const MAX_RECORDS = 48;
    const obs = new MutationObserver((mutations) => {
      for (const m of mutations) {
        if (records.length >= MAX_RECORDS) {
          globalThis.__piObsTruncated = true;
          return;
        }
        if (m.type === "childList") {
          for (const added of m.addedNodes) {
            if (records.length >= MAX_RECORDS) { globalThis.__piObsTruncated = true; return; }
            if (added.nodeType === 1 && !isHidden(added)) {
              const desc = describeEl(added);
              if (desc) records.push({ kind: "added", target: desc });
            } else if (added.nodeType === 3) {
              const t = cleanInline(added.nodeValue || "").trim().slice(0, 80);
              if (t) records.push({ kind: "text", target: describeEl(m.target), value: t });
            }
          }
          for (const removed of m.removedNodes) {
            if (records.length >= MAX_RECORDS) { globalThis.__piObsTruncated = true; return; }
            if (removed.nodeType === 1) {
              const desc = describeEl(removed);
              if (desc) records.push({ kind: "removed", target: desc });
            }
          }
        } else if (m.type === "attributes" && m.target.nodeType === 1) {
          const val = m.target.getAttribute(m.attributeName);
          records.push({
            kind: "attr",
            target: describeEl(m.target),
            name: m.attributeName,
            value: val === null ? null : String(val).slice(0, 80),
          });
        } else if (m.type === "characterData") {
          const t = cleanInline(m.target.nodeValue || "").trim().slice(0, 80);
          if (t) records.push({ kind: "text", target: describeEl(m.target.parentElement), value: t });
        }
      }
    });
    if (document.documentElement) {
      obs.observe(document.documentElement, {
        childList: true,
        subtree: true,
        characterData: true,
        attributes: true,
        attributeFilter: [
          "aria-expanded", "aria-selected", "aria-checked", "aria-invalid", "aria-hidden",
          "disabled", "open", "hidden", "class", "value", "href"
        ],
      });
    }
    globalThis.__piObs = obs;
    globalThis.__piObsRecords = records;
    globalThis.__piObsTruncated = false;
    return true;
  }

  function endObserve() {
    if (globalThis.__piObs) {
      try { globalThis.__piObs.disconnect(); } catch {}
      globalThis.__piObs = null;
    }
    const records = globalThis.__piObsRecords || [];
    const truncated = Boolean(globalThis.__piObsTruncated);
    globalThis.__piObsRecords = [];
    globalThis.__piObsTruncated = false;
    return { records, truncated };
  }

  function showAnnotations(boxes, fullPage) {
    clearAnnotations();
    const palette = ["#e11d48", "#2563eb", "#059669", "#d97706", "#7c3aed", "#0891b2"];
    const root = document.createElement("div");
    root.id = "__pi_som_overlay";
    root.setAttribute("data-pi-internal", "1");
    root.style.cssText = fullPage
      ? "position:absolute;left:0;top:0;width:0;height:0;pointer-events:none;z-index:2147483647;"
      : "position:fixed;inset:0;pointer-events:none;z-index:2147483647;overflow:hidden;";
    const scrollX = fullPage ? window.scrollX : 0;
    const scrollY = fullPage ? window.scrollY : 0;
    for (let i = 0; i < boxes.length; i++) {
      const b = boxes[i];
      const color = palette[i % palette.length];
      const box = document.createElement("div");
      box.style.cssText =
        `position:absolute;left:${b.x + scrollX}px;top:${b.y + scrollY}px;` +
        `width:${Math.max(2, b.width)}px;height:${Math.max(2, b.height)}px;` +
        `border:2px solid ${color};box-sizing:border-box;background:${color}18;`;
      const tag = document.createElement("span");
      tag.textContent = b.ref;
      tag.style.cssText =
        `position:absolute;left:-2px;top:-16px;background:${color};color:#fff;` +
        `font:700 11px/14px monospace;padding:1px 4px;border-radius:2px;white-space:nowrap;`;
      box.appendChild(tag);
      root.appendChild(box);
    }
    (document.documentElement || document.body).appendChild(root);
    return boxes.length;
  }

  function clearAnnotations() {
    const existing = document.getElementById("__pi_som_overlay");
    if (existing) existing.remove();
    return true;
  }

  globalThis.__piBrowserLib = {
    collectDocument,
    extractSpec,
    extractLinks,
    extractTables,
    extractMetadata,
    describeEl,
    beginObserve,
    endObserve,
    showAnnotations,
    clearAnnotations,
  };
  return true;
})()"##;
