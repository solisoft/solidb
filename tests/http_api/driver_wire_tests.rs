//! The MessagePack driver on a real server, with frames a client should not
//! send (card #1187): an unknown command and a payload that is not
//! MessagePack are answered with an error and the connection goes on; a
//! frame larger than allowed is refused and the connection closed; a frame
//! cut short, and a command before authentication, leave the server
//! answering everyone else.

use serde_json::{json, Value};
use solidb::driver::protocol::{encode_command, Command, Response, DRIVER_MAGIC};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command as Process, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const PASSWORD: &str = "wire-pass-1";

struct Server {
    child: Child,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(dir: &std::path::Path) -> Server {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Process::new(env!("CARGO_BIN_EXE_solidb"))
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--data-dir",
        ])
        .arg(dir)
        .args(["--no-lua", "--dev"])
        .env("SOLIDB_ADMIN_PASSWORD", PASSWORD)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let s = Server { child, port };
    let began = Instant::now();
    loop {
        if let Ok(mut c) = s.connect() {
            if matches!(c.call(&json!({"cmd": "ping"})), Some(Response::Pong { .. })) {
                return s;
            }
        }
        assert!(
            began.elapsed() < Duration::from_secs(30),
            "the server did not answer"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct Conn(TcpStream);

impl Server {
    fn connect(&self) -> std::io::Result<Conn> {
        let mut s = TcpStream::connect(("127.0.0.1", self.port))?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        s.write_all(DRIVER_MAGIC)?;
        Ok(Conn(s))
    }
}

impl Conn {
    fn send_raw(&mut self, frame: &[u8]) {
        self.0.write_all(frame).unwrap();
    }

    /// The next response, or `None` once the server closed the connection.
    fn read(&mut self) -> Option<Response> {
        let mut len = [0u8; 4];
        self.0.read_exact(&mut len).ok()?;
        let mut payload = vec![0u8; u32::from_be_bytes(len) as usize];
        self.0.read_exact(&mut payload).ok()?;
        rmp_serde::from_slice(&payload).ok()
    }

    fn call(&mut self, cmd: &Value) -> Option<Response> {
        let cmd: Command = serde_json::from_value(cmd.clone()).unwrap();
        self.0.write_all(&encode_command(&cmd).unwrap()).ok()?;
        self.read()
    }
}

fn frame(payload: &[u8]) -> Vec<u8> {
    let mut f = (payload.len() as u32).to_be_bytes().to_vec();
    f.extend_from_slice(payload);
    f
}

fn is_error(r: &Option<Response>) -> bool {
    matches!(r, Some(Response::Error { .. }))
}

#[test]
fn bad_frames_are_refused_and_the_server_goes_on() {
    let tmp = TempDir::new().unwrap();
    let s = start(tmp.path());

    // An unknown command, then a payload that is not MessagePack: each an
    // error, and the same connection still answers.
    let mut c = s.connect().unwrap();
    let unknown = rmp_serde::to_vec_named(&json!({"cmd": "no_such_command"})).unwrap();
    c.send_raw(&frame(&unknown));
    assert!(is_error(&c.read()), "an unknown command");
    c.send_raw(&frame(&[0xc1, 0xff, 0x00, 0x13]));
    assert!(is_error(&c.read()), "a payload that is not MessagePack");
    assert!(matches!(
        c.call(&json!({"cmd": "ping"})),
        Some(Response::Pong { .. })
    ));

    // Before authentication: a query is refused, a frame of 64 MB is
    // refused and the connection closed.
    let refused = c.call(
        &json!({"cmd": "query", "database": "_system", "sdbql": "RETURN 1", "bind_vars": null}),
    );
    assert!(is_error(&refused), "a query before auth: {refused:?}");
    c.send_raw(&(64u32 << 20).to_be_bytes());
    assert!(is_error(&c.read()), "a frame of 64 MB");
    assert!(
        c.read().is_none(),
        "the connection stays open after a frame too large"
    );

    // A frame announced at 100 bytes, cut at 10, and the client gone.
    let mut cut = s.connect().unwrap();
    cut.send_raw(&100u32.to_be_bytes());
    cut.send_raw(&[0x81; 10]);
    drop(cut);

    // Everyone else is still answered, authenticated work included.
    let mut c = s.connect().unwrap();
    let auth = c.call(
        &json!({"cmd": "auth", "database": "_system", "username": "admin", "password": PASSWORD}),
    );
    assert!(matches!(auth, Some(Response::Ok { .. })), "{auth:?}");
    assert!(matches!(
        c.call(&json!({"cmd": "create_database", "name": "w"})),
        Some(Response::Ok { .. })
    ));
    assert!(matches!(
        c.call(&json!({"cmd": "create_collection", "database": "w", "name": "c", "type": null})),
        Some(Response::Ok { .. })
    ));
    let inserted = c.call(
        &json!({"cmd": "insert", "database": "w", "collection": "c", "key": "k1",
        "document": {"n": 1, "s": "été"}}),
    );
    assert!(
        matches!(inserted, Some(Response::Ok { .. })),
        "{inserted:?}"
    );
    match c.call(&json!({"cmd": "query", "database": "w", "sdbql": "FOR d IN c RETURN d.s", "bind_vars": null})) {
        Some(Response::Ok { data, .. }) => assert_eq!(data, Some(json!(["été"]))),
        other => panic!("{other:?}"),
    }
}
