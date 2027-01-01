use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, UdpSocket};
use std::os::fd::FromRawFd;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gfn_input::{PhoneGamepad, PhoneGamepadState};
use serde_json::Value;

const PORT: u16 = 8765;
const WEBSOCKET_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HTTP_HEADERS: usize = 8192;
const MAX_FRAME_SIZE: usize = 2048;
const POLL_TIMEOUT: Duration = Duration::from_millis(100);
const GAMEPAD_STATE_TIMEOUT: Duration = Duration::from_millis(400);
const PAIRING_TIMEOUT: Duration = Duration::from_secs(3);

pub struct Server {
    info: String,
    quit: Arc<AtomicBool>,
    active: Arc<Mutex<Option<TcpStream>>>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    pub fn start(gamepad: PhoneGamepad) -> io::Result<Self> {
        let listener = bind_listener()?;
        let pin = pairing_pin()?;
        let info = format!(
            "Open {} on your phone while connected to this local network, then enter pairing code {}.",
            local_url(),
            pin
        );
        let quit = Arc::new(AtomicBool::new(false));
        let thread_quit = Arc::clone(&quit);
        let active = Arc::new(Mutex::new(None));
        let thread_active = Arc::clone(&active);
        let worker = thread::Builder::new().name("virtual-gamepad".into()).spawn(move || {
            serve(listener, gamepad, pin, thread_quit, thread_active);
        })?;
        Ok(Self { info, quit, active, thread: Some(worker) })
    }

    pub fn info(&self) -> &str {
        &self.info
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Release);
        if let Some(stream) = lock(&self.active).as_ref() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if let Some(worker) = self.thread.take()
            && worker.join().is_err()
        {
            eprintln!("virtual gamepad server thread panicked");
        }
    }
}

fn serve(
    listener: TcpListener,
    gamepad: PhoneGamepad,
    pin: String,
    quit: Arc<AtomicBool>,
    active: Arc<Mutex<Option<TcpStream>>>,
) {
    while !quit.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let active_stream = match stream.try_clone() {
                    Ok(stream) => stream,
                    Err(error) => {
                        eprintln!("virtual gamepad socket clone: {error}");
                        continue;
                    }
                };
                {
                    let mut current = lock(&active);
                    if quit.load(Ordering::Acquire) {
                        break;
                    }
                    *current = Some(active_stream);
                }
                if let Err(error) = handle_client(stream, &gamepad, &pin, &quit) {
                    if !quit.load(Ordering::Acquire) {
                        eprintln!("virtual gamepad client: {error}");
                    }
                }
                lock(&active).take();
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(25)),
            Err(error) => {
                eprintln!("virtual gamepad listener: {error}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
    gamepad.disconnect();
}

fn handle_client(
    stream: TcpStream,
    gamepad: &PhoneGamepad,
    pin: &str,
    quit: &AtomicBool,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    let mut reader = BufReader::new(stream);
    let (request, headers) = read_request(&mut reader)?;
    match (request.as_str(), headers.get("upgrade").map(String::as_str)) {
        ("GET / HTTP/1.1", _) | ("GET / HTTP/1.0", _) => {
            let body = PAGE.as_bytes();
            let stream = reader.get_mut();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\r\n",
                body.len()
            )?;
            stream.write_all(body)
        }
        (path, Some(upgrade)) if path.starts_with("GET /ws ") && upgrade.eq_ignore_ascii_case("websocket") => {
            websocket(&mut reader, &headers, gamepad, pin, quit)
        }
        _ => {
            let stream = reader.get_mut();
            stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        }
    }
}

fn read_request(
    reader: &mut BufReader<TcpStream>,
) -> io::Result<(String, std::collections::HashMap<String, String>)> {
    let mut size = 0;
    let request = read_header_line(reader, MAX_HTTP_HEADERS)?;
    size += request.len();
    let mut headers = std::collections::HashMap::new();
    loop {
        let line = read_header_line(reader, MAX_HTTP_HEADERS - size)?;
        size += line.len();
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    Ok((request.trim_end().to_owned(), headers))
}

fn read_header_line(reader: &mut BufReader<TcpStream>, remaining: usize) -> io::Result<String> {
    let mut line = Vec::new();
    loop {
        if line.len() >= remaining {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "HTTP headers too large"));
        }
        let mut byte = [0];
        reader.read_exact(&mut byte)?;
        line.push(byte[0]);
        if byte[0] == b'\n' {
            return String::from_utf8(line)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "HTTP header is not UTF-8"));
        }
    }
}

fn websocket(
    reader: &mut BufReader<TcpStream>,
    headers: &std::collections::HashMap<String, String>,
    gamepad: &PhoneGamepad,
    pin: &str,
    quit: &AtomicBool,
) -> io::Result<()> {
    let connection_upgrades = headers
        .get("connection")
        .is_some_and(|value| value.to_ascii_lowercase().contains("upgrade"));
    if !connection_upgrades || headers.get("sec-websocket-version").map(String::as_str) != Some("13")
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid WebSocket upgrade"));
    }
    let key = headers
        .get("sec-websocket-key")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing WebSocket key"))?;
    let accept = base64(&sha1(format!("{key}{WEBSOCKET_GUID}").as_bytes()));
    let stream = reader.get_mut();
    write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    )?;
    stream.flush()?;
    stream.set_read_timeout(Some(POLL_TIMEOUT))?;

    let connected_at = Instant::now();
    let mut last_state_update = None;
    let mut authenticated = false;
    loop {
        if quit.load(Ordering::Acquire) {
            break;
        }
        let now = Instant::now();
        if authenticated {
            if last_state_update.is_some_and(|last| state_timed_out(last, now)) {
                break;
            }
        } else if now.duration_since(connected_at) >= PAIRING_TIMEOUT {
            break;
        }
        let frame = match read_frame(reader) {
            Ok(Some(frame)) => frame,
            Ok(None) => continue,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) if is_timeout(&error) => break,
            Err(error) => return Err(error),
        };
        match frame.opcode {
            0x8 => {
                write_frame(reader.get_mut(), 0x8, &frame.payload)?;
                break;
            }
            0x9 => write_frame(reader.get_mut(), 0xA, &frame.payload)?,
            0xA => {}
            0x1 if !authenticated => {
                let paired = serde_json::from_slice::<Value>(&frame.payload).ok().and_then(|value| {
                    value["pair"]
                        .as_str()
                        .map(|candidate| constant_time_eq(candidate.as_bytes(), pin.as_bytes()))
                }).unwrap_or(false);
                if !paired {
                    write_frame(reader.get_mut(), 0x1, br#"{"paired":false}"#)?;
                    for _ in 0..30 {
                        if quit.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    break;
                }
                if !gamepad.update(PhoneGamepadState::default()) {
                    write_frame(
                        reader.get_mut(),
                        0x1,
                        br#"{"paired":false,"error":"All controller slots are in use"}"#,
                    )?;
                    break;
                }
                authenticated = true;
                last_state_update = Some(Instant::now());
                write_frame(reader.get_mut(), 0x1, br#"{"paired":true}"#)?;
            }
            0x1 if authenticated => match parse_state(&frame.payload) {
                Ok(state) => {
                    if gamepad.update(state) {
                        last_state_update = Some(Instant::now());
                    }
                }
                Err(error) => {
                    write_frame(reader.get_mut(), 0x1, format!(r#"{{"error":"{}"}}"#, error).as_bytes())?
                }
            },
            _ => {
                write_frame(reader.get_mut(), 0x8, &[])?;
                break;
            }
        }
    }
    if authenticated {
        gamepad.disconnect();
    }
    Ok(())
}

struct Frame {
    opcode: u8,
    payload: Vec<u8>,
}

fn read_frame(reader: &mut BufReader<TcpStream>) -> io::Result<Option<Frame>> {
    let mut first = [0u8; 1];
    match reader.read(&mut first) {
        Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "WebSocket closed")),
        Ok(_) => {}
        Err(error) if is_timeout(&error) => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut second = [0u8; 1];
    reader.read_exact(&mut second)?;
    let fin = first[0] & 0x80 != 0;
    let opcode = first[0] & 0x0f;
    let masked = second[0] & 0x80 != 0;
    if !fin || first[0] & 0x70 != 0 || !masked {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "unsupported WebSocket frame"));
    }
    let mut length = u64::from(second[0] & 0x7f);
    if length == 126 {
        let mut extended = [0u8; 2];
        reader.read_exact(&mut extended)?;
        length = u64::from(u16::from_be_bytes(extended));
    } else if length == 127 {
        let mut extended = [0u8; 8];
        reader.read_exact(&mut extended)?;
        length = u64::from_be_bytes(extended);
    }
    if length > MAX_FRAME_SIZE as u64 || (opcode >= 0x8 && length > 125) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "WebSocket frame too large"));
    }
    let mut mask = [0u8; 4];
    reader.read_exact(&mut mask)?;
    let mut payload = vec![0u8; length as usize];
    reader.read_exact(&mut payload)?;
    for (index, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[index % mask.len()];
    }
    Ok(Some(Frame { opcode, payload }))
}

fn write_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut header = vec![0x80 | opcode];
    match payload.len() {
        length @ 0..=125 => header.push(length as u8),
        length @ 126..=65535 => {
            header.push(126);
            header.extend_from_slice(&(length as u16).to_be_bytes());
        }
        length => {
            header.push(127);
            header.extend_from_slice(&(length as u64).to_be_bytes());
        }
    }
    stream.write_all(&header)?;
    stream.write_all(payload)?;
    stream.flush()
}

fn parse_state(bytes: &[u8]) -> Result<PhoneGamepadState, &'static str> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| "invalid JSON")?;
    let integer = |key: &str| value[key].as_i64().ok_or("missing or invalid state field");
    let buttons = integer("buttons")?;
    let in_range = |key: &str, min: i64, max: i64| -> Result<i64, &'static str> {
        let number = integer(key)?;
        if (min..=max).contains(&number) { Ok(number) } else { Err("state field out of range") }
    };
    if !(0..=u16::MAX as i64).contains(&buttons) {
        return Err("buttons out of range");
    }
    Ok(PhoneGamepadState {
        buttons: buttons as u16,
        lx: in_range("lx", i16::MIN as i64, i16::MAX as i64)? as i16,
        ly: in_range("ly", i16::MIN as i64, i16::MAX as i64)? as i16,
        rx: in_range("rx", i16::MIN as i64, i16::MAX as i64)? as i16,
        ry: in_range("ry", i16::MIN as i64, i16::MAX as i64)? as i16,
        lt: in_range("lt", 0, u8::MAX as i64)? as u8,
        rt: in_range("rt", 0, u8::MAX as i64)? as u8,
    })
}

fn pairing_pin() -> io::Result<String> {
    let mut random = [0u8; 4];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(format!("{:08}", u32::from_ne_bytes(random) % 100_000_000))
}

fn bind_listener() -> io::Result<TcpListener> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let enabled: libc::c_int = 1;
    let mut address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    #[cfg(any(target_vendor = "apple", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly"))]
    {
        address.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
    }
    address.sin_family = libc::AF_INET as libc::sa_family_t;
    address.sin_port = PORT.to_be();
    address.sin_addr.s_addr = libc::INADDR_ANY;
    let configured = || {
        let reuse = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                (&enabled as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if reuse != 0 {
            return Err(io::Error::last_os_error());
        }
        let bound = unsafe {
            libc::bind(
                fd,
                (&address as *const libc::sockaddr_in).cast(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if bound != 0 {
            return Err(io::Error::last_os_error());
        }
        let listening = unsafe { libc::listen(fd, 8) };
        if listening != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    if let Err(error) = configured() {
        unsafe { libc::close(fd) };
        return Err(error);
    }
    let listener = unsafe { TcpListener::from_raw_fd(fd) };
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn local_url() -> String {
    let address = UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| {
            socket.connect("192.0.2.1:9")?;
            socket.local_addr()
        })
        .map(|address| address.ip().to_string())
        .unwrap_or_else(|_| "<TV-IP>".into());
    format!("http://{address}:{PORT}")
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len() && left.iter().zip(right).fold(0u8, |diff, (a, b)| diff | (a ^ b)) == 0
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

fn state_timed_out(last_update: Instant, now: Instant) -> bool {
    now.duration_since(last_update) >= GAMEPAD_STATE_TIMEOUT
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn sha1(input: &[u8]) -> [u8; 20] {
    let mut message = input.to_vec();
    let bit_len = (message.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    let (mut h0, mut h1, mut h2, mut h3, mut h4) = (0x67452301u32, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0);
    for block in message.chunks_exact(64) {
        let mut words = [0u32; 80];
        for (index, chunk) in block.chunks_exact(4).enumerate() {
            words[index] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for index in 16..80 {
            words[index] = (words[index - 3] ^ words[index - 8] ^ words[index - 14] ^ words[index - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (index, word) in words.iter().enumerate() {
            let (f, k) = match index {
                0..=19 => ((b & c) | (!b & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let next = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*word);
            (a, b, c, d, e) = (next, a, b.rotate_left(30), c, d);
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    let mut digest = [0u8; 20];
    for (chunk, word) in digest.chunks_exact_mut(4).zip([h0, h1, h2, h3, h4]) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    digest
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = *chunk.get(1).unwrap_or(&0);
        let c = *chunk.get(2).unwrap_or(&0);
        encoded.push(TABLE[usize::from(a >> 2)] as char);
        encoded.push(TABLE[usize::from(((a & 0x03) << 4) | (b >> 4))] as char);
        encoded.push(if chunk.len() > 1 { TABLE[usize::from(((b & 0x0f) << 2) | (c >> 6))] as char } else { '=' });
        encoded.push(if chunk.len() > 2 { TABLE[usize::from(c & 0x3f)] as char } else { '=' });
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_complete_xinput_state_and_bounds_every_field() {
        let state = parse_state(br#"{"buttons":4097,"lx":-32768,"ly":32767,"rx":0,"ry":-1,"lt":255,"rt":128}"#).unwrap();
        assert_eq!(
            state,
            PhoneGamepadState { buttons: 4097, lx: i16::MIN, ly: i16::MAX, rx: 0, ry: -1, lt: 255, rt: 128 }
        );
        assert_eq!(
            parse_state(br#"{"buttons":65536,"lx":0,"ly":0,"rx":0,"ry":0,"lt":0,"rt":0}"#),
            Err("buttons out of range")
        );
        assert_eq!(
            parse_state(br#"{"buttons":0,"lx":32768,"ly":0,"rx":0,"ry":0,"lt":0,"rt":0}"#),
            Err("state field out of range")
        );
    }

    #[test]
    fn websocket_accept_matches_rfc6455_example() {
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        assert_eq!(
            base64(&sha1(format!("{key}{WEBSOCKET_GUID}").as_bytes())),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn pairing_code_comparison_checks_length_and_content() {
        assert!(constant_time_eq(b"12345678", b"12345678"));
        assert!(!constant_time_eq(b"12345678", b"12345679"));
        assert!(!constant_time_eq(b"12345678", b"1234567"));
    }

    #[test]
    fn gamepad_state_timeout_allows_jitter_but_expires_after_four_hundred_ms() {
        let now = Instant::now();
        assert!(!state_timed_out(now - Duration::from_millis(399), now));
        assert!(state_timed_out(now - GAMEPAD_STATE_TIMEOUT, now));
    }
}

const PAGE: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no,viewport-fit=cover">
<meta name="theme-color" content="#101216"><title>OpenNOW Phone Gamepad</title>
<style>
:root{color-scheme:dark;font:16px system-ui,sans-serif;--bg:#101216;--pad:#272b34;--edge:#535b69;--hi:#76b900;--txt:#f2f4f7;--dim:#a4aab4}
*{box-sizing:border-box;-webkit-user-select:none;user-select:none;-webkit-tap-highlight-color:transparent}
html,body{margin:0;width:100%;height:100%;overflow:hidden;background:var(--bg);color:var(--txt);touch-action:none}
body{display:flex;flex-direction:column;padding:env(safe-area-inset-top) 14px env(safe-area-inset-bottom);gap:10px}
header{height:42px;display:flex;align-items:center;justify-content:space-between;color:var(--dim);font-size:13px}
#status{display:flex;align-items:center;gap:7px}#lamp{width:9px;height:9px;border-radius:50%;background:#c78d29}#lamp.on{background:var(--hi)}
#pair{display:flex;gap:6px;align-items:center}input{width:110px;padding:7px;border:1px solid var(--edge);border-radius:8px;background:#1a1e25;color:var(--txt);font-size:16px;letter-spacing:2px;user-select:text;-webkit-user-select:text;touch-action:auto}
button{font:inherit;color:var(--txt);border:1px solid var(--edge);background:var(--pad);border-radius:14px;touch-action:none}
#connect{padding:7px 10px;font-size:13px}
main{flex:1;min-height:0;display:grid;grid-template-columns:1fr minmax(100px,18vw) 1fr;align-items:center;gap:2vw}
.side{height:100%;display:flex;align-items:center;justify-content:space-around;min-width:0}
.column{height:92%;display:flex;flex-direction:column;justify-content:space-around;align-items:center}
.row{display:flex;gap:8px;align-items:center;justify-content:center}
.round{width:clamp(48px,8vw,82px);height:clamp(48px,8vw,82px);border-radius:50%;font-weight:700;box-shadow:inset 0 -4px 0 #171a20}
.small{width:clamp(50px,7vw,72px);height:42px;border-radius:13px;font-size:clamp(12px,2vw,17px)}
.dpad{width:clamp(48px,7vw,70px);height:clamp(48px,7vw,70px);border-radius:12px;font-size:22px}
.stick{position:relative;width:min(30vw,34vh,200px);height:min(30vw,34vh,200px);min-width:105px;min-height:105px;border:2px solid var(--edge);border-radius:50%;background:radial-gradient(circle,#343945,#191c22);touch-action:none}
.nub{position:absolute;width:43%;height:43%;left:28.5%;top:28.5%;border-radius:50%;background:linear-gradient(#697181,#414754);border:2px solid #87909f;pointer-events:none;box-shadow:0 3px 8px #0009}
.sticklabel{font-size:11px;color:var(--dim);text-align:center;margin-top:3px}
.center{display:flex;flex-direction:column;gap:16px;align-items:center}.center button{width:92px;height:38px;border-radius:10px;font-size:13px}
.active{background:#405122!important;border-color:var(--hi)!important}
.rotate{display:none;position:absolute;inset:0;background:var(--bg);z-index:5;align-items:center;justify-content:center;color:var(--txt)}
@media(orientation:portrait){.rotate{display:flex}}
@media(max-height:430px){header{height:34px}.small{height:34px}.column{height:100%}.stick{width:min(27vw,34vh);height:min(27vw,34vh)}}
</style></head>
<body><div class="rotate">Rotate your phone to landscape</div>
<header><div id="status"><i id="lamp"></i><span id="label">Not connected</span></div>
<div id="pair"><input id="pin" inputmode="numeric" autocomplete="one-time-code" maxlength="8" placeholder="PIN"><button id="connect">Connect</button></div></header>
<main>
<section class="side"><div class="column"><div class="row"><button class="small" data-trigger="lt">LT</button><button class="small" data-bit="256">LB</button></div>
<div class="stick" data-stick="left"><div class="nub"></div></div><div class="sticklabel">LEFT STICK</div><button class="small" data-bit="64">L3</button></div>
<div class="column"><button class="dpad" data-bit="1">▲</button><div class="row"><button class="dpad" data-bit="4">◀</button><button class="dpad" data-bit="8">▶</button></div><button class="dpad" data-bit="2">▼</button></div></section>
<section class="center"><button data-bit="32">BACK</button><button data-bit="16">START</button></section>
<section class="side"><div class="column"><div class="row"><button class="small" data-bit="512">RB</button><button class="small" data-trigger="rt">RT</button></div>
<div class="stick" data-stick="right"><div class="nub"></div></div><div class="sticklabel">RIGHT STICK</div><button class="small" data-bit="128">R3</button></div>
<div class="column"><div class="row"><button class="round" data-bit="16384">X</button><button class="round" data-bit="32768">Y</button></div><div class="row"><button class="round" data-bit="8192">B</button><button class="round" data-bit="4096">A</button></div></div></section>
</main>
<script>
(() => {
    'use strict';

    const $ = id => document.getElementById(id);
    const pin = $('pin');
    const label = $('label');
    const lamp = $('lamp');
    let socket = null;
    let retry = null;
    let paired = false;
    let lx = 0, ly = 0, rx = 0, ry = 0, buttons = 0, lt = 0, rt = 0;
    let sendTimer = null;
    const activeSticks = new Map();
    const bits = new Map();
    const triggerPointers = new Map();
    const buttonPointers = new Map();

    function status(text, connected = false) {
        label.textContent = text;
        lamp.classList.toggle('on', connected);
    }

    function send() {
        if (!paired || !socket || socket.readyState !== WebSocket.OPEN) return;
        socket.send(JSON.stringify({ buttons, lx, ly, rx, ry, lt, rt }));
    }

    function setBit(bit, pressed) {
        if (pressed) buttons |= bit;
        else buttons &= ~bit;
        send();
    }

    function releaseAll() {
        for (const [pointerId, bit] of buttonPointers) {
            const count = (bits.get(bit) || 1) - 1;
            if (count <= 0) {
                bits.delete(bit);
                buttons &= ~bit;
            } else {
                bits.set(bit, count);
            }
        }
        buttonPointers.clear();
        bits.clear();
        triggerPointers.clear();
        activeSticks.clear();
        buttons = 0;
        lt = rt = lx = ly = rx = ry = 0;
        document.querySelectorAll('.active').forEach(element => element.classList.remove('active'));
        document.querySelectorAll('.nub').forEach(nub => nub.style.transform = '');
        send();
    }

    function connect() {
        clearTimeout(retry);
        if (socket) {
            socket.onclose = null;
            socket.close();
        }
        paired = false;
        status('Connecting…');
        const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:';
        socket = new WebSocket(`${scheme}//${location.host}/ws`);
        socket.onopen = () => {
            socket.send(JSON.stringify({ pair: pin.value.trim() }));
            status('Checking PIN…');
        };
        socket.onmessage = event => {
            let message;
            try {
                message = JSON.parse(event.data);
            } catch {
                return;
            }
            if (message.paired === true) {
                paired = true;
                status('Connected', true);
                send();
                if (!sendTimer) sendTimer = setInterval(send, 16);
            } else if (message.paired === false) {
                status(message.error || 'PIN rejected');
                socket.close();
            }
        };
        socket.onerror = () => status('Connection error');
        socket.onclose = () => {
            paired = false;
            clearInterval(sendTimer);
            sendTimer = null;
            releaseAll();
            status('Reconnecting…');
            retry = setTimeout(connect, 1200);
        };
    }

    $('connect').addEventListener('click', connect);

    document.querySelectorAll('[data-bit]').forEach(button => {
        const bit = Number(button.dataset.bit);
        button.addEventListener('pointerdown', event => {
            event.preventDefault();
            button.setPointerCapture(event.pointerId);
            buttonPointers.set(event.pointerId, bit);
            bits.set(bit, (bits.get(bit) || 0) + 1);
            button.classList.add('active');
            setBit(bit, true);
        });
        const release = event => {
            if (!buttonPointers.has(event.pointerId)) return;
            buttonPointers.delete(event.pointerId);
            const count = (bits.get(bit) || 1) - 1;
            if (count <= 0) {
                bits.delete(bit);
                button.classList.remove('active');
                setBit(bit, false);
            } else {
                bits.set(bit, count);
            }
        };
        button.addEventListener('pointerup', release);
        button.addEventListener('pointercancel', release);
    });

    document.querySelectorAll('[data-trigger]').forEach(button => {
        const key = button.dataset.trigger;
        button.addEventListener('pointerdown', event => {
            event.preventDefault();
            button.setPointerCapture(event.pointerId);
            triggerPointers.set(event.pointerId, key);
            button.classList.add('active');
            if (key === 'lt') lt = 255;
            else rt = 255;
            send();
        });
        const release = event => {
            if (!triggerPointers.has(event.pointerId)) return;
            triggerPointers.delete(event.pointerId);
            if ([...triggerPointers.values()].includes(key)) return;
            if (key === 'lt') lt = 0;
            else rt = 0;
            button.classList.remove('active');
            send();
        };
        button.addEventListener('pointerup', release);
        button.addEventListener('pointercancel', release);
    });

    function moveStick(element, event) {
        const rect = element.getBoundingClientRect();
        const cx = rect.left + rect.width / 2;
        const cy = rect.top + rect.height / 2;
        const radius = rect.width * 0.34;
        let dx = (event.clientX - cx) / radius;
        let dy = (event.clientY - cy) / radius;
        const length = Math.hypot(dx, dy);
        if (length > 1) {
            dx /= length;
            dy /= length;
        }
        const x = Math.round(dx * 32767);
        const y = Math.round(dy * 32767);
        if (element.dataset.stick === 'left') {
            lx = x;
            ly = y;
        } else {
            rx = x;
            ry = y;
        }
        element.querySelector('.nub').style.transform = `translate(${dx * rect.width * 0.34}px, ${dy * rect.height * 0.34}px)`;
        send();
    }

    document.querySelectorAll('[data-stick]').forEach(element => {
        element.addEventListener('pointerdown', event => {
            event.preventDefault();
            if ([...activeSticks.values()].includes(element)) return;
            activeSticks.set(event.pointerId, element);
            element.setPointerCapture(event.pointerId);
            moveStick(element, event);
        });
        element.addEventListener('pointermove', event => {
            if (activeSticks.get(event.pointerId) === element) moveStick(element, event);
        });
        const release = event => {
            if (activeSticks.get(event.pointerId) !== element) return;
            activeSticks.delete(event.pointerId);
            if (element.dataset.stick === 'left') lx = ly = 0;
            else rx = ry = 0;
            element.querySelector('.nub').style.transform = '';
            send();
        };
        element.addEventListener('pointerup', release);
        element.addEventListener('pointercancel', release);
    });

    document.addEventListener('contextmenu', event => event.preventDefault());
    document.addEventListener('selectstart', event => {
        if (event.target !== pin) event.preventDefault();
    });
    window.addEventListener('pagehide', releaseAll);
    status('Enter the TV pairing PIN');
})();
</script></body></html>"##;
