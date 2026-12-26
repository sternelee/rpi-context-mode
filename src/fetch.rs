//! Bounded HTTP(S) fetch with SSRF guard and HTML→text conversion.

use crate::util::html_to_text;
use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs};
use std::time::Duration;
use url::Url;

pub const MAX_FETCH_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const FETCH_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone)]
pub struct Fetched {
    pub final_url: String,
    pub text: String,
    pub bytes: usize,
    pub kind: &'static str,
}

fn strict_mode() -> bool {
    matches!(
        std::env::var("RPI_CONTEXT_MODE_STRICT_FETCH").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

/// Classify an IP address for the fetch SSRF policy.
pub fn classify_ip(ip: IpAddr) -> &'static str {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let a = octets[0];
            let b = octets[1];
            if a == 169 && b == 254 {
                return "block";
            }
            if a == 0 {
                return "block";
            }
            if a >= 224 {
                return "block";
            }
            if a == 127 || a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
            {
                return "private";
            }
            "public"
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return classify_ip(IpAddr::V4(mapped));
            }
            let segments = v6.segments();
            if v6.is_unspecified() {
                return "block";
            }
            if (segments[0] & 0xffc0) == 0xfe80 {
                return "block";
            }
            if (segments[0] & 0xff00) == 0xff00 {
                return "block";
            }
            if v6.is_loopback() || (segments[0] & 0xfe00) == 0xfc00 {
                return "private";
            }
            "public"
        }
    }
}

pub fn validate_url(raw: &str) -> Result<Url, String> {
    if raw.len() > 2048 {
        return Err("URL is too long (max 2048 bytes)".into());
    }
    let parsed = Url::parse(raw).map_err(|_| "invalid URL".to_string())?;
    match parsed.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(format!(
                "URL scheme \"{scheme}\" not allowed (only http: and https:)"
            ))
        }
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?;
    let host_ip = host.trim_start_matches('[').trim_end_matches(']');
    let port = parsed.port_or_known_default().unwrap_or(80);
    let strict = strict_mode();
    if let Ok(ip) = host_ip.parse::<IpAddr>() {
        let class = classify_ip(ip);
        if class == "block" {
            return Err(format!(
                "URL host {host} is blocked (link-local / IMDS / multicast / reserved)"
            ));
        }
        if class == "private" && strict {
            return Err(format!(
                "URL host {host} resolves to a private IP — blocked under RPI_CONTEXT_MODE_STRICT_FETCH=1"
            ));
        }
        return Ok(parsed);
    }
    match (host_ip, port).to_socket_addrs() {
        Ok(addresses) => {
            let mut saw_any = false;
            for address in addresses {
                saw_any = true;
                let class = classify_ip(address.ip());
                if class == "block" {
                    return Err(format!(
                        "URL host \"{host}\" resolves to {} — blocked (link-local / IMDS / multicast / reserved)",
                        address.ip()
                    ));
                }
                if class == "private" && strict {
                    return Err(format!(
                        "URL host \"{host}\" resolves to private IP {} — blocked under RPI_CONTEXT_MODE_STRICT_FETCH=1",
                        address.ip()
                    ));
                }
            }
            if !saw_any {
                return Err(format!("DNS lookup failed for \"{host}\": no addresses"));
            }
            Ok(parsed)
        }
        Err(error) => Err(format!(
            "DNS lookup failed for \"{host}\": {error} — transient DNS error; retry once before falling back"
        )),
    }
}

pub fn fetch(raw_url: &str) -> Result<Fetched, String> {
    let mut current = validate_url(raw_url)?;
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(FETCH_TIMEOUT_SECS))
        .redirects(0)
        .user_agent(concat!("rpi-context-mode/", env!("CARGO_PKG_VERSION")))
        .build();
    for redirect in 0..=MAX_REDIRECTS {
        validate_url(current.as_str())?;
        let response = match agent.get(current.as_str()).call() {
            Ok(response) => response,
            Err(ureq::Error::Status(code, response)) => {
                if matches!(code, 301 | 302 | 303 | 307 | 308) {
                    let location = response
                        .header("location")
                        .ok_or_else(|| format!("HTTP {code} redirect without Location header"))?;
                    current = current
                        .join(location)
                        .map_err(|error| format!("invalid redirect URL: {error}"))?;
                    if redirect == MAX_REDIRECTS {
                        return Err(format!("too many redirects (max {MAX_REDIRECTS})"));
                    }
                    continue;
                }
                return Err(format!("HTTP {code}"));
            }
            Err(error) => return Err(format!("fetch failed: {error}")),
        };
        if let Some(length) = response.header("content-length") {
            if let Ok(length) = length.parse::<usize>() {
                if length > MAX_FETCH_BYTES {
                    return Err(format!(
                        "response too large: Content-Length {length} exceeds {MAX_FETCH_BYTES}"
                    ));
                }
            }
        }
        let content_type = response
            .header("content-type")
            .unwrap_or("text/plain")
            .to_string();
        let mut bytes = Vec::new();
        response
            .into_reader()
            .take((MAX_FETCH_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("cannot read response body: {error}"))?;
        if bytes.len() > MAX_FETCH_BYTES {
            return Err(format!(
                "response too large: exceeds {MAX_FETCH_BYTES} bytes"
            ));
        }
        let raw = String::from_utf8_lossy(&bytes).into_owned();
        let lower_ct = content_type.to_ascii_lowercase();
        let (text, kind) = if lower_ct.contains("application/json") || lower_ct.contains("+json") {
            match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(value) => (serde_json::to_string_pretty(&value).unwrap_or(raw), "json"),
                Err(_) => (raw, "text"),
            }
        } else if lower_ct.contains("text/html")
            || lower_ct.contains("application/xhtml")
            || lower_ct.contains("text/xml")
            || lower_ct.contains("application/xml")
        {
            (html_to_text(&raw), "html")
        } else {
            (raw, "text")
        };
        if text.trim().is_empty() {
            return Err(format!("fetched {} but got empty content", current));
        }
        return Ok(Fetched {
            final_url: current.to_string(),
            bytes: bytes.len(),
            text,
            kind,
        });
    }
    Err(format!("too many redirects (max {MAX_REDIRECTS})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_ssrf_ranges_and_schemes() {
        assert!(validate_url("file:///etc/passwd").is_err());
        assert!(validate_url("javascript:alert(1)").is_err());
        assert!(validate_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_url("http://0.0.0.0/").is_err());
        assert!(validate_url("http://224.0.0.1/").is_err());
        assert!(validate_url("http://[ff02::1]/").is_err());
    }

    #[test]
    fn allows_loopback_by_default() {
        assert!(validate_url("http://127.0.0.1:8080/docs").is_ok());
        assert!(validate_url("http://localhost:8080/docs").is_ok());
        assert!(validate_url("http://[::1]:8080/docs").is_ok());
    }

    #[test]
    fn fetch_local_html_converts_and_strips_scripts() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request);
            let body = "<html><body><h1>Local Docs</h1><p>Hello &amp; world</p><script>evil()</script></body></html>";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        let fetched = fetch(&format!("http://{addr}/doc")).unwrap();
        assert_eq!(fetched.kind, "html");
        assert!(fetched.text.contains("# Local Docs"), "{}", fetched.text);
        assert!(fetched.text.contains("Hello & world"), "{}", fetched.text);
        assert!(!fetched.text.contains("evil"), "{}", fetched.text);
        server.join().unwrap();
    }

    #[test]
    fn classify_ipv4_and_ipv6() {
        assert_eq!(classify_ip("127.0.0.1".parse().unwrap()), "private");
        assert_eq!(classify_ip("169.254.169.254".parse().unwrap()), "block");
        assert_eq!(classify_ip("8.8.8.8".parse().unwrap()), "public");
        assert_eq!(classify_ip("fe80::1".parse().unwrap()), "block");
        assert_eq!(classify_ip("::1".parse().unwrap()), "private");
    }
}
