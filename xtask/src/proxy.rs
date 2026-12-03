//! Forward `/api/*` requests from the dev server to the Watchgrid server,
//! so the UI can run against the real API with live reload. Plain HTTP/1.1,
//! one request per connection, WebSocket upgrades passed through; dev-only.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;

/// `http://host:port` → `host:port`
fn authority(base: &str) -> &str {
    base.trim_start_matches("http://").split('/').next().unwrap_or("127.0.0.1:8090")
}

/// `head` is the request line plus header lines (each ending in CRLF);
/// the body, if any, is still unread in `reader`.
pub fn forward(client: &mut TcpStream, reader: &mut BufReader<TcpStream>, head: &[String], base: &str) -> io::Result<()> {
    let chunked = head.iter().skip(1).any(|h| {
        h.split_once(':')
            .is_some_and(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked"))
    });
    let body = if chunked {
        read_chunked_raw(reader)?
    } else {
        let length = head
            .iter()
            .skip(1)
            .find_map(|h| {
                let (k, v) = h.split_once(':')?;
                k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
            })
            .unwrap_or(0);
        let mut buf = vec![0u8; length];
        reader.read_exact(&mut buf)?;
        buf
    };

    let target = authority(base);
    let mut upstream = match TcpStream::connect(target) {
        Ok(s) => s,
        Err(e) => {
            let reason = json_escape(&format!("Watchgrid server at {target} is not reachable: {e}"));
            let msg = format!(r#"{{"status":502,"code":"bad_gateway","message":"{reason}"}}"#);
            return write!(client, "HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}", msg.len());
        }
    };

    // WebSocket handshakes must keep `Connection: Upgrade` and the browser's
    // `Host` header (so WebSocket `Origin` matches `Host` in dev too).
    let upgrade = head.iter().skip(1).any(|h| h.to_ascii_lowercase().starts_with("upgrade:"));
    let mut has_host = false;
    let mut out = String::new();
    for (i, line) in head.iter().enumerate() {
        let name = line.split(':').next().unwrap_or("").to_ascii_lowercase();
        if i > 0 && name == "host" {
            has_host = true;
        }
        if i > 0 && name == "connection" && !upgrade {
            continue;
        }
        out.push_str(line.trim_end());
        out.push_str("\r\n");
    }
    if !has_host {
        out.push_str(&format!("Host: {target}\r\n"));
    }
    if !upgrade {
        out.push_str("Connection: close\r\n");
    }
    out.push_str("\r\n");
    upstream.write_all(out.as_bytes())?;
    upstream.write_all(&body)?;

    // Flush any bytes that BufReader already pulled off the socket (e.g. an
    // initial WebSocket frame coalesced with the upgrade handshake) without
    // blocking for more data before the server's 101 response goes back.
    if upgrade {
        let buffered = reader.buffer().to_vec();
        if !buffered.is_empty() {
            reader.consume(buffered.len());
            upstream.write_all(&buffered)?;
        }
    }

    // Pump both directions until either side closes.
    let mut to_upstream = upstream.try_clone()?;
    let mut from_client = client.try_clone()?;
    let pump = std::thread::spawn(move || {
        let _ = io::copy(&mut from_client, &mut to_upstream);
        let _ = to_upstream.shutdown(std::net::Shutdown::Write);
    });
    let _ = io::copy(&mut upstream, client);
    let _ = client.shutdown(std::net::Shutdown::Both);
    let _ = pump.join();
    Ok(())
}

/// Read an HTTP/1.1 `Transfer-Encoding: chunked` body, preserving the exact
/// wire framing so it can be forwarded unchanged to upstream.
fn read_chunked_raw(reader: &mut impl BufRead) -> io::Result<Vec<u8>> {
    let mut raw = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunked body"));
        }
        raw.extend_from_slice(line.as_bytes());
        let size_hex = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"))?;
        if size == 0 {
            // Read optional trailer headers until the terminating empty line.
            loop {
                let mut trailer = String::new();
                let n = reader.read_line(&mut trailer)?;
                raw.extend_from_slice(trailer.as_bytes());
                if n == 0 || trailer == "\r\n" || trailer == "\n" {
                    return Ok(raw);
                }
            }
        }
        let chunk_len = size.checked_add(2).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "chunk too large"))?;
        let mut chunk = vec![0u8; chunk_len]; // payload + trailing CRLF
        reader.read_exact(&mut chunk)?;
        raw.extend_from_slice(&chunk);
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str(r#"\""#),
            '\\' => out.push_str(r"\\"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!(r"\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}
