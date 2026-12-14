//! Kryvanta Continuity v1.0 client for Mirrovex.
//!
//! Probes Kryvanta peers (Olyvexis, Lunixis, iDesk) over LAN/USB (`GET /api/continuity/info`),
//! sends files via Kryvanta Drop (`POST /api/continuity/drop`), and pushes universal clipboard
//! text (`POST /api/continuity/clipboard`) with 6-digit session PIN authentication.

use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const ENDPOINT_INFO: &str = "/api/continuity/info";
pub const ENDPOINT_DROP: &str = "/api/continuity/drop";
pub const ENDPOINT_CLIPBOARD: &str = "/api/continuity/clipboard";
pub const HEADER_PIN: &str = "X-Kryvanta-Pin";
pub const HEADER_FILE_NAME: &str = "X-File-Name";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContinuityPeer {
    pub host: String,
    pub port: u16,
    pub app: String,
    pub version: String,
    pub device: String,
    pub https: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl ContinuityPeer {
    pub fn web_url(&self, pin: &str) -> String {
        let scheme = if self.https { "https" } else { "http" };
        if pin.trim().is_empty() {
            format!("{scheme}://{}:{}/", self.host, self.port)
        } else {
            format!("{scheme}://{}:{}/?pin={}", self.host, self.port, pin.trim())
        }
    }
}

#[derive(Deserialize)]
struct InfoPayload {
    protocol: u32,
    app: String,
    version: String,
    device: String,
    port: u16,
    https: bool,
    #[serde(default)]
    capabilities: Vec<String>,
}

fn connect_http(host: &str, port: u16, timeout: Duration) -> Result<TcpStream> {
    let addr: SocketAddr = (host, port)
        .to_socket_addrs()
        .with_context(|| format!("resolve {host}:{port}"))?
        .next()
        .context("no resolved address")?;
    let stream = TcpStream::connect_timeout(&addr, timeout)
        .with_context(|| format!("connect to {host}:{port}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    Ok(stream)
}

fn read_http_response(stream: &mut TcpStream) -> Result<(u16, String)> {
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .context("malformed HTTP status line")?;
    let mut content_len: Option<usize> = None;
    let mut header_count = 0;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        header_count += 1;
        if header_count > 64 {
            bail!("too many response headers");
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse::<usize>().ok();
        }
    }
    let mut body = Vec::new();
    if let Some(len) = content_len {
        let capped = len.min(256 * 1024);
        body.resize(capped, 0);
        reader.read_exact(&mut body)?;
    } else {
        reader.take(256 * 1024).read_to_end(&mut body)?;
    }
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

/// Probe a host/port for a Kryvanta Continuity v1 peer.
pub fn probe_peer(host: &str, port: u16) -> Result<ContinuityPeer> {
    let clean_host = host.trim();
    if clean_host.is_empty() {
        bail!("host is empty");
    }
    let mut stream = connect_http(clean_host, port, Duration::from_secs(2))?;
    let req = format!(
        "GET {ENDPOINT_INFO} HTTP/1.1\r\nHost: {clean_host}:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;
    let (status, body) = read_http_response(&mut stream)?;
    if status != 200 {
        bail!("peer returned HTTP {status}");
    }
    let parsed: InfoPayload =
        serde_json::from_str(&body).context("invalid continuity info JSON")?;
    if parsed.protocol != 1 {
        bail!("unsupported continuity protocol v{}", parsed.protocol);
    }
    Ok(ContinuityPeer {
        host: clean_host.to_string(),
        port: if parsed.port > 0 { parsed.port } else { port },
        app: parsed.app,
        version: parsed.version,
        device: parsed.device,
        https: parsed.https,
        capabilities: parsed.capabilities,
    })
}

/// Send a local file to a Kryvanta peer via PIN-authenticated Kryvanta Drop.
pub fn drop_file(host: &str, port: u16, pin: &str, path: &Path) -> Result<String> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid file name")?;
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let len = file.metadata()?.len();
    if len > 256 * 1024 * 1024 {
        bail!("file exceeds 256 MB Continuity Drop limit");
    }
    let encoded_name = percent_encode(file_name);
    let mut stream = connect_http(host.trim(), port, Duration::from_secs(30))?;
    let header = format!(
        "POST {ENDPOINT_DROP} HTTP/1.1\r\n\
         Host: {}:{port}\r\n\
         {HEADER_PIN}: {}\r\n\
         {HEADER_FILE_NAME}: {encoded_name}\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Length: {len}\r\n\
         Connection: close\r\n\r\n",
        host.trim(),
        pin.trim(),
    );
    stream.write_all(header.as_bytes())?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        stream.write_all(&buf[..n])?;
    }
    stream.flush()?;
    let (status, body) = read_http_response(&mut stream)?;
    if status == 401 || status == 403 {
        bail!("invalid pairing PIN (HTTP {status})");
    }
    if !(200..300).contains(&status) {
        bail!("drop rejected (HTTP {status}): {}", body.trim());
    }
    Ok(file_name.to_string())
}

/// Push UTF-8 clipboard text to a Kryvanta peer.
pub fn push_clipboard(host: &str, port: u16, pin: &str, text: &str) -> Result<()> {
    let payload = serde_json::json!({ "text": text }).to_string();
    let mut stream = connect_http(host.trim(), port, Duration::from_secs(5))?;
    let req = format!(
        "POST {ENDPOINT_CLIPBOARD} HTTP/1.1\r\n\
         Host: {}:{port}\r\n\
         {HEADER_PIN}: {}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {payload}",
        host.trim(),
        pin.trim(),
        payload.len(),
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;
    let (status, body) = read_http_response(&mut stream)?;
    if status == 401 || status == 403 {
        bail!("invalid pairing PIN (HTTP {status})");
    }
    if !(200..300).contains(&status) {
        bail!("clipboard push failed (HTTP {status}): {}", body.trim());
    }
    Ok(())
}

pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_encode_preserves_safe_chars_and_encodes_spaces_utf8() {
        assert_eq!(percent_encode("test-1.png"), "test-1.png");
        assert_eq!(percent_encode("my file.pdf"), "my%20file.pdf");
    }

    #[test]
    fn peer_web_url_formats_pin_and_scheme() {
        let peer = ContinuityPeer {
            host: "192.168.1.50".into(),
            port: 8080,
            app: "lunixis".into(),
            version: "1.0.0".into(),
            device: "Galaxy".into(),
            https: false,
            capabilities: vec!["drop".into()],
        };
        assert_eq!(
            peer.web_url("123456"),
            "http://192.168.1.50:8080/?pin=123456"
        );
        assert_eq!(peer.web_url(""), "http://192.168.1.50:8080/");
    }
}
