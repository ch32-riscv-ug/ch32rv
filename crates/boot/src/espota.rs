//! en: The upload protocol of arduino-esp32's `espota.py` (ArduinoOTA), as its 4.0.0 speaks it:
//! an invitation over UDP (`0 <tcp port> <size> <md5>`), a PBKDF2-HMAC-SHA256 challenge when the
//! board has a password, then the board connects to this host's TCP port, takes the image and
//! says `OK`. The older MD5 challenge (a 32-digit nonce) is not spoken.
//! ja: arduino-esp32 4.0.0 の `espota.py` と同じ方式。UDP で誘い、パスワードがあれば
//! PBKDF2-HMAC-SHA256 で答え、ボードが PC の TCP の口に繋いで像を受け取る。古い MD5 の認証は話さない。

use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use md5::Md5;
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const DEFAULT_PORT: u16 = 3232;
const ROUNDS: u32 = 10_000;
const CHUNK: usize = 1024;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum EspotaError {
    #[error("network: {0}")]
    Io(#[from] io::Error),
    #[error("listening on TCP port {0}: {1}")]
    Listen(u16, io::Error),
    #[error("no answer from {0}")]
    NoBoard(SocketAddr),
    #[error("the board asks for a password")]
    NeedPassword,
    #[error("the board refused the password ({0})")]
    WrongPassword(String),
    /// The challenge of arduino-esp32 before 3.3.1 (and arduino-pico).
    #[error("the board uses the old MD5 authentication, which ch32rv does not speak")]
    OldAuth,
    #[error("the board answered the invitation with `{0}`")]
    Unexpected(String),
    /// It accepted the invitation and never connected.
    #[error("the board accepted but did not connect to TCP port {0} of this host")]
    NoConnection(u16),
    #[error("the connection ended after {sent} of {total} bytes: {cause}")]
    Broken {
        sent: usize,
        total: usize,
        cause: String,
    },
    /// The board's own words, after or during the transfer.
    #[error("the board reported `{0}`")]
    Reported(String),
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// The response to `AUTH <nonce>`: the password's SHA-256 (hex) through PBKDF2 with
/// `nonce:cnonce` as the salt, then SHA-256 of `key:nonce:cnonce`.
fn response(password: &str, nonce: &str, cnonce: &str) -> String {
    let secret = hex(&Sha256::digest(password.as_bytes()));
    let mut key = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(
        secret.as_bytes(),
        format!("{nonce}:{cnonce}").as_bytes(),
        ROUNDS,
        &mut key,
    );
    hex(&Sha256::digest(
        format!("{}:{nonce}:{cnonce}", hex(&key)).as_bytes(),
    ))
}

/// A client nonce that differs each time.
fn client_nonce(md5: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    hex(&Sha256::digest(
        format!("{md5}{now}{}", std::process::id()).as_bytes(),
    ))
}

enum Heard {
    Text(String),
    Connected(TcpStream),
    Nothing,
}

/// en: The UDP answer or the board's connection, whichever comes first: when the UDP `OK` was
/// lost, the board connects all the same. ja: UDP の返事か、ボードの接続か、先に来た方。
fn listen(udp: Option<&UdpSocket>, tcp: &TcpListener, board: IpAddr, wait: Duration) -> Heard {
    let deadline = Instant::now() + wait;
    let mut buf = [0u8; 256];
    while Instant::now() < deadline {
        if let Ok((s, from)) = tcp.accept()
            && from.ip().to_canonical() == board.to_canonical()
        {
            return Heard::Connected(s);
        }
        if let Some(Ok(n)) = udp.map(|u| u.recv(&mut buf)) {
            let t = String::from_utf8_lossy(&buf[..n]).trim().to_owned();
            return Heard::Text(printable(&t));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Heard::Nothing
}

fn printable(t: &str) -> String {
    t.chars().filter(|c| !c.is_control()).collect()
}

/// en: Write `image` to the board at `addr`; it connects back to `host_port` (0: any free one).
/// ja: `addr` のボードに書く。ボードは `host_port`(0 なら空いた口)に繋いでくる。
pub fn upload(
    addr: SocketAddr,
    image: &[u8],
    password: Option<&str>,
    host_port: u16,
    progress: &mut dyn FnMut(usize),
) -> Result<(), EspotaError> {
    let any: IpAddr = if addr.is_ipv4() {
        Ipv4Addr::UNSPECIFIED.into()
    } else {
        Ipv6Addr::UNSPECIFIED.into()
    };
    let tcp = TcpListener::bind((any, host_port)).map_err(|e| EspotaError::Listen(host_port, e))?;
    tcp.set_nonblocking(true)?;
    let port = tcp.local_addr()?.port();
    let md5 = hex(&Md5::digest(image));
    let invitation = format!("0 {port} {} {md5}\n", image.len());
    let mut accepted = false;
    for _ in 0..6 {
        // A socket of its own for each try: an answer to an earlier invitation (whose nonce the
        // board has replaced since) does not come here.
        let udp = UdpSocket::bind((any, 0))?;
        udp.connect(addr)?;
        udp.set_nonblocking(true)?;
        let _ = udp.send(invitation.as_bytes());
        let mut heard = listen(Some(&udp), &tcp, addr.ip(), Duration::from_secs(2));
        if let Heard::Text(t) = &heard
            && let Some(nonce) = t.strip_prefix("AUTH ")
        {
            let nonce = nonce.trim();
            let Some(password) = password.filter(|_| nonce.len() == 64) else {
                // Let the board out of its wait for the answer, as espota.py does.
                let _ = udp.send(b"200 0 0\n");
                return Err(if nonce.len() == 64 {
                    EspotaError::NeedPassword
                } else {
                    EspotaError::OldAuth
                });
            };
            let cnonce = client_nonce(&md5);
            let answer = response(password, nonce, &cnonce);
            let _ = udp.send(format!("200 {cnonce} {answer}\n").as_bytes());
            // The board computes the same 10000 rounds (1.5 s on a CH32V407).
            heard = listen(Some(&udp), &tcp, addr.ip(), Duration::from_secs(10));
            if let Heard::Text(t) = &heard
                && t != "OK"
            {
                return Err(EspotaError::WrongPassword(t.clone()));
            }
        }
        match heard {
            Heard::Connected(s) => return send(s, image, progress),
            Heard::Text(t) if t == "OK" => {
                accepted = true;
                break;
            }
            Heard::Text(t) => return Err(EspotaError::Unexpected(t)),
            Heard::Nothing => {}
        }
    }
    if !accepted {
        return Err(EspotaError::NoBoard(addr));
    }
    match listen(None, &tcp, addr.ip(), Duration::from_secs(15)) {
        Heard::Connected(s) => send(s, image, progress),
        _ => Err(EspotaError::NoConnection(port)),
    }
}

/// What the board has said on the connection: byte counts in decimal, run together, then `OK` or
/// the text of an error.
#[derive(Default)]
struct Said(String);

impl Said {
    fn words(&self) -> &str {
        self.0
            .trim_start_matches(|c: char| c.is_ascii_digit() || c.is_whitespace())
    }
    fn ok(&self) -> bool {
        self.words().starts_with("OK")
    }
    fn failed(&self) -> bool {
        !self.ok() && !matches!(self.words(), "" | "O")
    }
}

fn send(
    mut s: TcpStream,
    image: &[u8],
    progress: &mut dyn FnMut(usize),
) -> Result<(), EspotaError> {
    // An accepted socket keeps the listener's non-blocking mode on some systems.
    s.set_nonblocking(false)?;
    s.set_nodelay(true)?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut said = Said::default();
    let mut sent = 0;
    // One reply is read per piece, as espota.py does; a piece the board took in two reads leaves
    // one more reply, read with a later piece or at the end.
    for piece in image.chunks(CHUNK) {
        let r = s.write_all(piece).and_then(|()| hear(&mut s, &mut said));
        if said.failed() {
            return Err(reported(&mut s, said));
        }
        if let Err(e) = r {
            return Err(EspotaError::Broken {
                sent,
                total: image.len(),
                cause: e.to_string(),
            });
        }
        sent += piece.len();
        progress(sent);
    }
    // The last erase, write and check.
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    loop {
        if said.ok() {
            return Ok(());
        }
        if said.failed() {
            return Err(reported(&mut s, said));
        }
        if let Err(e) = hear(&mut s, &mut said) {
            return Err(EspotaError::Broken {
                sent,
                total: image.len(),
                cause: format!("no result from the board: {e}"),
            });
        }
    }
}

fn hear(s: &mut TcpStream, said: &mut Said) -> io::Result<()> {
    let mut buf = [0u8; 128];
    match s.read(&mut buf)? {
        0 => Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "the board closed the connection",
        )),
        n => {
            said.0
                .push_str(&printable(&String::from_utf8_lossy(&buf[..n])));
            Ok(())
        }
    }
}

/// The error text, with what of it is still on the way.
fn reported(s: &mut TcpStream, mut said: Said) -> EspotaError {
    let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
    while said.0.len() < 4096 && hear(s, &mut said).is_ok() {}
    EspotaError::Reported(said.words().to_owned())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    /// Against Python's hashlib, as espota.py computes it.
    #[test]
    fn the_response_is_espotas() {
        assert_eq!(
            response("secret", &"ab".repeat(32), &"cd".repeat(32)),
            "fce184ed9eac53e20d63774181eba724e15860c78e2cfced68d88821b36963bf"
        );
    }

    #[derive(Clone, Copy)]
    enum End {
        Ok,
        Md5,
        Close,
    }

    /// ArduinoOTA's side. `password`: challenge with it. `lose_ok`: connect without the UDP `OK`.
    fn board(password: Option<&'static str>, lose_ok: bool, end: End) -> SocketAddr {
        let u = UdpSocket::bind("127.0.0.1:0").unwrap();
        u.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let addr = u.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut b = [0u8; 256];
            let (n, from) = u.recv_from(&mut b).unwrap();
            let t = String::from_utf8_lossy(&b[..n]).into_owned();
            let f: Vec<&str> = t.split_whitespace().collect();
            let (port, size) = (f[1].parse::<u16>().unwrap(), f[2].parse::<usize>().unwrap());
            let md5 = f[3].to_owned();
            if let Some(pw) = password {
                let nonce = "5a".repeat(32);
                u.send_to(format!("AUTH {nonce}").as_bytes(), from).unwrap();
                let (n, from) = u.recv_from(&mut b).unwrap();
                let t = String::from_utf8_lossy(&b[..n]).into_owned();
                let f: Vec<&str> = t.split_whitespace().collect();
                if f[2] != response(pw, &nonce, f[1]) {
                    u.send_to(b"Authentication Failed", from).unwrap();
                    return;
                }
            }
            if !lose_ok {
                u.send_to(b"OK", from).unwrap();
            }
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let mut got = Vec::new();
            let mut b = [0u8; 700];
            while got.len() < size {
                let n = c.read(&mut b).unwrap();
                got.extend_from_slice(&b[..n]);
                c.write_all(n.to_string().as_bytes()).unwrap();
                if matches!(end, End::Close) && got.len() > size / 2 {
                    return;
                }
            }
            assert_eq!(hex(&Md5::digest(&got)), md5);
            c.write_all(if matches!(end, End::Ok) {
                b"OK"
            } else {
                b"ERROR md5"
            })
            .unwrap();
        });
        addr
    }

    fn run(addr: SocketAddr, password: Option<&str>) -> Result<(), EspotaError> {
        let image: Vec<u8> = (0..20_001u32).map(|i| (i / 3) as u8).collect();
        upload(addr, &image, password, 0, &mut |_| {})
    }

    #[test]
    fn uploads() {
        run(board(None, false, End::Ok), None).unwrap();
        run(board(None, true, End::Ok), None).unwrap();
        run(board(Some("secret"), false, End::Ok), Some("secret")).unwrap();
    }

    #[test]
    fn failures() {
        assert!(matches!(
            run(board(Some("secret"), false, End::Ok), Some("nope")),
            Err(EspotaError::WrongPassword(_))
        ));
        assert!(matches!(
            run(board(Some("secret"), false, End::Ok), None),
            Err(EspotaError::NeedPassword)
        ));
        match run(board(None, false, End::Md5), None) {
            Err(EspotaError::Reported(t)) => assert_eq!(t, "ERROR md5"),
            r => panic!("{r:?}"),
        }
        assert!(matches!(
            run(board(None, false, End::Close), None),
            Err(EspotaError::Broken { .. })
        ));
    }
}
