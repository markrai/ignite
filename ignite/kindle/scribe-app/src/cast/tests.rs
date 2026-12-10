//! End-to-end session tests: the real transport against a loopback receiver written to the
//! PROTOCOL.md rules (and, when python3 is available, against the reference receiver in
//! tv-receivers/roku). No Roku, no LAN.

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::protocol::{self as p, header, Frame, FrameReader, Kind, Sequence, SessionKey};
use super::remote::{Direction, Navigation, Refusal, Surface};
use super::transport::{OutboundPage, PageKind, SenderConfig};
use super::*;
use crate::app_ui::UiCommand;
use crate::prefs::Experiments;

fn enabled() -> Enablement {
    Enablement::from_preferences(&Experiments { roku_cast: true }).unwrap()
}

fn store(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ignite-cast-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(dir: &std::path::Path) -> SenderConfig {
    SenderConfig {
        name: "Kindle Scribe".into(),
        store: dir.to_path_buf(),
    }
}

fn page(n: u32) -> OutboundPage {
    OutboundPage {
        kind: PageKind::Notebook,
        title: "Notebook".into(),
        page: n,
        total: 5,
        rtl: false,
        width: 40,
        height: 60,
        stride: 40,
        gray: vec![255; 40 * 60],
        epoch: 0,
    }
}

/// The next frame, or `None` once the sender closed. Invalid frames fail the test.
fn try_read_frame(sock: &mut TcpStream, auth: Option<&SessionKey>) -> Option<Frame> {
    use std::io::Read;
    let mut reader = FrameReader::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let want = reader.wanted().min(buf.len());
        let n = sock.read(&mut buf[..want]).ok()?;
        if n == 0 {
            return None;
        }
        if let (_, Some(frame)) = reader.push(&buf[..n], auth).expect("valid frame") {
            return Some(frame);
        }
    }
}

fn read_frame(sock: &mut TcpStream, auth: Option<&SessionKey>) -> Frame {
    try_read_frame(sock, auth).expect("sender closed during the handshake")
}

fn write(
    sock: &mut TcpStream,
    kind: Kind,
    fields: serde_json::Map<String, Value>,
    auth: Option<&SessionKey>,
) {
    use std::io::Write;
    sock.write_all(&p::encode(kind, &fields, &[], auth).unwrap())
        .unwrap();
}

/// What the loopback receiver saw and did (fields are printed when an assertion fails).
#[derive(Debug)]
#[allow(dead_code)]
enum Seen {
    Pairing {
        caps: Vec<String>,
    },
    Authenticated {
        caps: Vec<String>,
    },
    Page {
        seq: i64,
        page: i64,
        width: i64,
        height: i64,
        png: bool,
    },
    Clear,
    Bye,
}

struct Script {
    code: &'static str,
    nav1: bool,
    /// Proves the key in WELCOME (false: an impostor).
    prove: bool,
    /// Keys sent after the first SHOWN: (key, shown seq; 0 = the PAGE just shown).
    keys: Vec<(&'static str, i64)>,
    /// Closes the connection right after the first page (a TV switched off mid-session).
    hang_up: bool,
}

/// One-connection receiver on loopback following ReceiverTask.brs.
/// A sender id and the key the receiver holds for it.
type Known = Option<(String, [u8; 32])>;

fn receiver(
    script: Script,
    known: Known,
) -> (SocketAddr, mpsc::Receiver<Seen>, thread::JoinHandle<Known>) {
    receiver_at("127.0.0.1:0", script, known)
}

/// [`receiver`] on a given address (a TV answering again where it was last seen).
fn receiver_at(
    bind: &str,
    script: Script,
    known: Known,
) -> (SocketAddr, mpsc::Receiver<Seen>, thread::JoinHandle<Known>) {
    let listener = TcpListener::bind(bind).unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let id = "0a".repeat(16);
        let nonce = "0b".repeat(16);
        let mut hello = header([
            ("proto", 1.into()),
            ("receiver", id.clone().into()),
            ("name", "Ignite TV - Test".into()),
            ("nonce", nonce.clone().into()),
            ("max_width", 1920.into()),
            ("max_height", 1080.into()),
            ("max_body", (p::MAX_BODY as i64).into()),
            ("formats", serde_json::json!(["png", "jpeg"])),
        ]);
        if script.nav1 {
            hello.insert("caps".into(), serde_json::json!(["nav1"]));
        }
        write(&mut sock, Kind::Hello, hello, None);
        let mut first = read_frame(&mut sock, None);
        let sender = first.header["sender"].as_str().unwrap().to_owned();
        let ctx = |frame: &Frame| {
            p::context(
                &id,
                &sender,
                &nonce,
                frame.header["nonce"].as_str().unwrap(),
            )
        };
        let mut key = None;
        if first.kind == Kind::Auth {
            let c = ctx(&first);
            if let Some((who, k)) = &known {
                if *who == sender && p::auth_mac(k, &c) == first.header["mac"] {
                    key = Some((*k, c));
                    let _ = tx.send(Seen::Authenticated {
                        caps: p::caps_field(&first.header).unwrap(),
                    });
                }
            }
            if key.is_none() {
                write(
                    &mut sock,
                    Kind::Error,
                    header([("code", "unpaired".into()), ("message", "pair".into())]),
                    None,
                );
                first = read_frame(&mut sock, None);
            }
        }
        if key.is_none() {
            assert_eq!(first.kind, Kind::Pair);
            let c = ctx(&first);
            let _ = tx.send(Seen::Pairing {
                caps: p::caps_field(&first.header).unwrap(),
            });
            let proof = read_frame(&mut sock, None);
            assert_eq!(proof.kind, Kind::PairProof);
            if proof.header["mac"] != p::pair_proof(script.code, &c) {
                write(
                    &mut sock,
                    Kind::Error,
                    header([("code", "bad_proof".into()), ("message", "no".into())]),
                    None,
                );
                return None;
            }
            key = Some((p::pair_key(script.code, &c), c));
        }
        let (k, c) = key.unwrap();
        let session = "cd".repeat(16);
        let welcome_key = if script.prove { k } else { [9; 32] };
        write(
            &mut sock,
            Kind::Welcome,
            header([
                ("session", session.clone().into()),
                ("paired", true.into()),
                ("mac", p::welcome_mac(&welcome_key, &c, &session).into()),
            ]),
            None,
        );
        let auth = SessionKey { key: k, session };
        let mut seq = Sequence::default();
        let mut keys = Some(script.keys);
        while let Some(frame) = try_read_frame(&mut sock, Some(&auth)) {
            seq.accept(&frame.header).unwrap();
            match frame.kind {
                Kind::Page => {
                    let n = frame.header["seq"].as_i64().unwrap();
                    let _ = tx.send(Seen::Page {
                        seq: n,
                        page: frame.header["page"].as_i64().unwrap(),
                        width: frame.header["width"].as_i64().unwrap(),
                        height: frame.header["height"].as_i64().unwrap(),
                        png: frame.body.starts_with(b"\x89PNG"),
                    });
                    write(
                        &mut sock,
                        Kind::Shown,
                        header([("seq", seq.next_out().into()), ("page_seq", n.into())]),
                        Some(&auth),
                    );
                    // Every scripted key follows the first page shown.
                    for (name, shown) in keys.take().unwrap_or_default() {
                        let shown = if shown == 0 { n } else { shown };
                        write(
                            &mut sock,
                            Kind::Key,
                            header([
                                ("seq", seq.next_out().into()),
                                ("key", name.into()),
                                ("shown", shown.into()),
                            ]),
                            Some(&auth),
                        );
                    }
                    if script.hang_up {
                        break;
                    }
                }
                Kind::Clear => {
                    let _ = tx.send(Seen::Clear);
                }
                Kind::Bye => {
                    let _ = tx.send(Seen::Bye);
                    break;
                }
                _ => {}
            }
        }
        Some((sender, k))
    });
    (address, rx, handle)
}

/// Polls the controller until `want` holds or `limit` passes.
fn until(
    controller: &mut CastController,
    limit: Duration,
    mut want: impl FnMut(&mut CastController, Option<Result<Navigation, Refusal>>) -> bool,
) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        let next = controller.poll(Instant::now());
        if want(controller, next) {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

fn connected(controller: &mut CastController) -> bool {
    until(controller, Duration::from_secs(5), |c, _| {
        matches!(c.status(), CastStatus::Connected { .. })
    })
}

#[test]
fn disabled_experiment_cannot_start_a_session() {
    assert!(Enablement::from_preferences(&Experiments::default()).is_none());
    let controller = CastController::new();
    assert!(!controller.is_active());
    assert_eq!(controller.status(), &CastStatus::Off);
}

#[test]
fn receivers_must_be_on_a_private_lan() {
    assert!(is_private_lan("192.168.1.20:8790".parse().unwrap()));
    assert!(is_private_lan("10.0.0.5:8790".parse().unwrap()));
    assert!(!is_private_lan("8.8.8.8:8790".parse().unwrap()));
    assert!(!is_private_lan("[fe80::1]:8790".parse().unwrap()));
    let mut controller = CastController::new();
    controller.start(
        enabled(),
        "8.8.8.8:8790".parse().unwrap(),
        config(&store("public")),
    );
    assert!(until(
        &mut controller,
        Duration::from_secs(3),
        |c, _| matches!(c.status(), CastStatus::Ended { .. })
    ));
    assert!(!controller.is_active());
}

#[test]
fn pairs_casts_and_navigates_then_reconnects_without_a_code() {
    let dir = store("pair");
    let (address, seen, handle) = receiver(
        Script {
            code: "123456",
            nav1: true,
            prove: true,
            hang_up: false,
            keys: vec![("right", 0), ("ok", 0)],
        },
        None,
    );
    let mut controller = CastController::new();
    controller.start(enabled(), address, config(&dir));
    assert!(until(
        &mut controller,
        Duration::from_secs(5),
        |c, _| matches!(c.status(), CastStatus::CodeNeeded { .. })
    ));
    assert!(!controller.enter_code("12345"), "codes are six digits");
    assert!(controller.enter_code("123456"));
    assert!(connected(&mut controller));
    assert_eq!(
        controller.status(),
        &CastStatus::Connected {
            receiver_name: "Ignite TV - Test".into(),
            nav1: true
        }
    );
    assert!(
        matches!(seen.recv_timeout(Duration::from_secs(5)).unwrap(), Seen::Pairing { caps } if caps == ["nav1"])
    );

    // The Kindle opens a notebook page and publishes it; RIGHT pressed on it becomes the same
    // UiCommand a local tap produces. OK has no notebook meaning yet.
    controller.set_display_owned(true);
    controller.enter(Surface::Notebook {
        page: 1,
        page_count: 5,
    });
    controller.publish(page(1));
    match seen.recv_timeout(Duration::from_secs(5)).unwrap() {
        Seen::Page {
            page,
            width,
            height,
            png,
            ..
        } => {
            assert_eq!((page, width, height, png), (1, 40, 60, true));
        }
        other => panic!("{other:?}"),
    }
    let mut results = Vec::new();
    assert!(until(&mut controller, Duration::from_secs(5), |_, next| {
        results.extend(next);
        results.len() == 2
    }));
    assert_eq!(results[0], Ok(Navigation::Notebook(UiCommand::NextPage)));
    assert_eq!(results[1], Err(Refusal::Unsupported));

    controller.stop();
    assert!(matches!(
        seen.recv_timeout(Duration::from_secs(5)).unwrap(),
        Seen::Bye
    ));
    let known = handle.join().unwrap().unwrap();

    // Second connection: the stored key authenticates silently.
    let (address, seen, handle) = receiver(
        Script {
            code: "000000",
            nav1: false,
            prove: true,
            hang_up: false,
            keys: vec![],
        },
        Some(known),
    );
    controller.start(enabled(), address, config(&dir));
    assert!(connected(&mut controller));
    assert_eq!(
        controller.status(),
        &CastStatus::Connected {
            receiver_name: "Ignite TV - Test".into(),
            nav1: false
        }
    );
    assert!(matches!(
        seen.recv_timeout(Duration::from_secs(5)).unwrap(),
        Seen::Authenticated { .. }
    ));
    controller.stop();
    handle.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn keys_from_an_earlier_context_are_refused() {
    let dir = store("stale");
    let (address, seen, handle) = receiver(
        Script {
            code: "654321",
            nav1: true,
            prove: true,
            hang_up: false,
            keys: vec![("right", 0)],
        },
        None,
    );
    let mut controller = CastController::new();
    controller.start(enabled(), address, config(&dir));
    assert!(until(
        &mut controller,
        Duration::from_secs(5),
        |c, _| matches!(c.status(), CastStatus::CodeNeeded { .. })
    ));
    controller.enter_code("654321");
    assert!(connected(&mut controller));
    assert!(matches!(
        seen.recv_timeout(Duration::from_secs(5)).unwrap(),
        Seen::Pairing { .. }
    ));
    controller.set_display_owned(true);
    controller.enter(Surface::Notebook {
        page: 1,
        page_count: 5,
    });
    controller.publish(page(1));
    assert!(matches!(
        seen.recv_timeout(Duration::from_secs(5)).unwrap(),
        Seen::Page { .. }
    ));
    // Wait until the PAGE is recorded as sent, then leave the context locally (BOOKS tapped on
    // the Kindle) before the key pressed on the old page arrives.
    thread::sleep(Duration::from_millis(200));
    controller.enter(Surface::Notebook {
        page: 0,
        page_count: 2,
    });
    let mut result = None;
    assert!(until(&mut controller, Duration::from_secs(5), |_, next| {
        result = next;
        result.is_some()
    }));
    assert_eq!(result, Some(Err(Refusal::Stale)));
    controller.stop();
    handle.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn baseline_receivers_cannot_send_nav1_keys() {
    let dir = store("baseline");
    let (address, _seen, handle) = receiver(
        Script {
            code: "111111",
            nav1: false,
            prove: true,
            hang_up: false,
            keys: vec![("back", 0)],
        },
        None,
    );
    let mut controller = CastController::new();
    controller.start(enabled(), address, config(&dir));
    assert!(until(
        &mut controller,
        Duration::from_secs(5),
        |c, _| matches!(c.status(), CastStatus::CodeNeeded { .. })
    ));
    controller.enter_code("111111");
    assert!(connected(&mut controller));
    controller.set_display_owned(true);
    controller.enter(Surface::Notebook {
        page: 1,
        page_count: 5,
    });
    controller.publish(page(1));
    assert!(until(&mut controller, Duration::from_secs(5), |c, _| {
        matches!(c.status(), CastStatus::Ended { reason } if reason.contains("bad key"))
    }));
    assert!(!controller.is_active());
    handle.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_impostor_receiver_gets_nothing() {
    let dir = store("impostor");
    let (address, seen, handle) = receiver(
        Script {
            code: "222222",
            nav1: true,
            prove: false,
            hang_up: false,
            keys: vec![],
        },
        None,
    );
    let mut controller = CastController::new();
    controller.start(enabled(), address, config(&dir));
    assert!(until(
        &mut controller,
        Duration::from_secs(5),
        |c, _| matches!(c.status(), CastStatus::CodeNeeded { .. })
    ));
    controller.enter_code("222222");
    assert!(until(&mut controller, Duration::from_secs(5), |c, _| {
        matches!(c.status(), CastStatus::Ended { reason } if reason.contains("prove"))
    }));
    controller.publish(page(0));
    assert!(matches!(
        seen.recv_timeout(Duration::from_secs(5)).unwrap(),
        Seen::Pairing { .. }
    ));
    assert!(
        seen.recv_timeout(Duration::from_millis(300)).is_err(),
        "no page reached the impostor"
    );
    handle.join().unwrap();
    assert!(
        PairingStore::new(&dir).load().receivers.is_empty(),
        "nothing was remembered"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

use super::pairing::PairingStore;

#[test]
fn stop_from_the_ui_never_waits_even_for_a_silent_receiver() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let hold = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        thread::sleep(Duration::from_secs(2));
        drop(sock);
    });
    let mut controller = CastController::new();
    controller.start(enabled(), address, config(&store("silent-ui")));
    thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    controller.stop();
    assert!(
        started.elapsed() < Duration::from_millis(50),
        "{:?}",
        started.elapsed()
    );
    assert!(!controller.is_active());
    assert!(controller.poll(Instant::now()).is_none());
    hold.join().unwrap();
}

#[test]
fn stopping_is_bounded_when_the_receiver_never_answers() {
    // Accepts the connection and never sends HELLO.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let hold = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        thread::sleep(Duration::from_secs(4));
        drop(sock);
    });
    let mut controller = CastController::new();
    controller.start(enabled(), address, config(&store("silent")));
    thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    controller.shutdown();
    assert!(
        started.elapsed() < transport::STOP_BUDGET + Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    hold.join().unwrap();
}

#[test]
fn display_loss_clears_the_tv_and_refuses_keys() {
    let dir = store("display");
    let (address, seen, handle) = receiver(
        Script {
            code: "333333",
            nav1: true,
            prove: true,
            hang_up: false,
            keys: vec![],
        },
        None,
    );
    let mut controller = CastController::new();
    controller.start(enabled(), address, config(&dir));
    assert!(until(
        &mut controller,
        Duration::from_secs(5),
        |c, _| matches!(c.status(), CastStatus::CodeNeeded { .. })
    ));
    controller.enter_code("333333");
    assert!(connected(&mut controller));
    let _ = seen.recv_timeout(Duration::from_secs(5)); // Pairing
    controller.set_display_owned(true);
    controller.enter(Surface::Reader {
        direction: Direction::LeftToRight,
        controls_open: false,
    });
    controller.publish(OutboundPage {
        kind: PageKind::Book,
        ..page(0)
    });
    assert!(matches!(
        seen.recv_timeout(Duration::from_secs(5)).unwrap(),
        Seen::Page { .. }
    ));
    controller.set_display_owned(false);
    assert!(matches!(
        seen.recv_timeout(Duration::from_secs(5)).unwrap(),
        Seen::Clear
    ));
    // The loop reports ownership on every pass: one loss clears the TV once.
    for _ in 0..5 {
        controller.set_display_owned(false);
    }
    assert!(
        seen.recv_timeout(Duration::from_millis(400)).is_err(),
        "no repeated CLEAR"
    );
    // Settings and other screens are never published.
    controller.set_display_owned(true);
    controller.enter(Surface::Other);
    assert!(matches!(
        seen.recv_timeout(Duration::from_secs(5)).unwrap(),
        Seen::Clear
    ));
    controller.publish(page(2));
    assert!(seen.recv_timeout(Duration::from_millis(300)).is_err());
    controller.stop();
    handle.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------------------------- reference

struct Reference(Child);

impl Drop for Reference {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The Python reference receiver (tv-receivers/roku/reference_receiver.py), when python3 exists.
fn reference_receiver(
    args: &[&str],
) -> Option<(
    Reference,
    SocketAddr,
    std::io::Lines<std::io::BufReader<std::process::ChildStdout>>,
)> {
    use std::io::BufRead;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../tv-receivers/roku");
    let script = root.join("reference_receiver.py");
    if !script.is_file() {
        return None;
    }
    let mut child = Command::new("python3")
        .arg("-I")
        .arg(&script)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .ok()?;
    let mut lines = std::io::BufReader::new(child.stdout.take()?).lines();
    let first = lines.next()?.ok()?;
    let port: u16 = first.strip_prefix("listening ")?.trim().parse().ok()?;
    Some((
        Reference(child),
        SocketAddr::from(([127, 0, 0, 1], port)),
        lines,
    ))
}

#[test]
fn interoperates_with_the_reference_receiver() {
    let dir = store("reference");
    let Some((_child, address, mut lines)) =
        reference_receiver(&["--code", "123456", "--nav1", "--keys", "left,down,ok,back"])
    else {
        eprintln!("SKIP: python3 or the reference receiver is unavailable");
        return;
    };
    let mut controller = CastController::new();
    controller.start(enabled(), address, config(&dir));
    assert!(until(
        &mut controller,
        Duration::from_secs(10),
        |c, _| matches!(c.status(), CastStatus::CodeNeeded { .. })
    ));
    assert!(controller.enter_code("123456"));
    assert!(connected(&mut controller));
    assert!(matches!(
        controller.status(),
        CastStatus::Connected { nav1: true, .. }
    ));
    controller.set_display_owned(true);
    controller.enter(Surface::Notebook {
        page: 2,
        page_count: 5,
    });
    controller.publish(page(2));
    let mut results = Vec::new();
    assert!(until(
        &mut controller,
        Duration::from_secs(10),
        |_, next| {
            results.extend(next);
            results.len() == 4
        }
    ));
    assert_eq!(
        results,
        vec![
            Ok(Navigation::Notebook(UiCommand::PreviousPage)),
            Err(Refusal::Unsupported),
            Err(Refusal::Unsupported),
            Ok(Navigation::Notebook(UiCommand::GoHome)),
        ]
    );
    controller.stop();
    let log: Vec<String> = lines
        .by_ref()
        .take_while(|l| l.as_ref().is_ok_and(|l| l != "closed"))
        .filter_map(Result::ok)
        .collect();
    assert!(
        log.iter().any(|l| l.starts_with("page 2 40x60 png")),
        "{log:?}"
    );
    assert!(log.iter().any(|l| l == "bye"), "{log:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------------ FT.4D.2b: the casting service

mod service_flow {
    use super::*;
    use crate::cast::service::{CastService, Phase};
    use std::net::SocketAddrV4;

    fn v4(address: SocketAddr) -> SocketAddrV4 {
        match address {
            SocketAddr::V4(v4) => v4,
            SocketAddr::V6(_) => unreachable!(),
        }
    }

    fn on() -> Experiments {
        Experiments { roku_cast: true }
    }

    /// Polls the service (as the reader loop does) until `want` holds or 5 s pass. Every poll
    /// must return promptly: nothing here may block the UI thread.
    fn wait(service: &mut CastService, mut want: impl FnMut(&CastService) -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            let started = Instant::now();
            while service.poll(Instant::now()).is_some() {}
            assert!(
                started.elapsed() < Duration::from_millis(100),
                "poll blocked"
            );
            if want(service) {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    fn reader() -> Surface {
        Surface::Reader {
            direction: Direction::LeftToRight,
            controls_open: false,
        }
    }

    #[test]
    fn pairs_then_reconnects_from_the_list_and_stop_or_disable_ends_it() {
        let dir = store("svc-flow");
        let script = |keys| Script {
            code: "654321",
            nav1: true,
            prove: true,
            hang_up: false,
            keys,
        };
        let (address, seen, handle) = receiver(script(vec![]), None);
        let mut service = CastService::new(&dir, on());
        assert!(service.view().rows.is_empty(), "no pairing yet");
        service.connect(v4(address), Some("Test TV".into()));
        assert_eq!(
            service.view().phase,
            Phase::Connecting {
                name: "Test TV".into()
            }
        );
        assert!(wait(&mut service, |s| matches!(
            s.view().phase,
            Phase::Pairing { .. }
        )));
        assert!(!service.enter_code("12345"), "six digits only");
        assert!(service.enter_code("654321"));
        assert!(wait(&mut service, |s| matches!(
            s.view().phase,
            Phase::Connected { nav1: true, .. }
        )));

        // A newly connected TV needs the page on the Kindle; publishing it satisfies that.
        let now = Instant::now();
        let controller = service.controller_mut();
        controller.enter(reader());
        controller.set_display_owned(true);
        assert!(controller.needs_page(now));
        controller.page_requested(now);
        assert!(!controller.needs_page(now), "asked once");
        assert!(
            controller.needs_page(now + Duration::from_secs(4)),
            "asked again later"
        );
        controller.publish(page(3));
        assert!(!controller.needs_page(now + Duration::from_secs(4)));
        assert!(matches!(
            seen.recv_timeout(Duration::from_secs(5)).unwrap(),
            Seen::Pairing { .. }
        ));
        assert!(matches!(
            seen.recv_timeout(Duration::from_secs(5)).unwrap(),
            Seen::Page {
                page: 3,
                png: true,
                ..
            }
        ));

        // Stop Casting: bounded, BYE reaches the TV (which clears its page), nothing dropped.
        let started = Instant::now();
        service.stop();
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "Stop Casting never waits on the network"
        );
        assert_eq!(service.view().phase, Phase::Idle);
        assert!(
            service.take_dropped().is_none(),
            "a user stop is not a drop"
        );
        assert!(matches!(
            seen.recv_timeout(Duration::from_secs(5)).unwrap(),
            Seen::Bye
        ));
        let known = handle.join().unwrap();

        // The paired TV is listed at its last address and reconnects without a code.
        let rows = service.view().rows;
        assert_eq!(rows.len(), 1);
        assert!(rows[0].paired && !rows[0].found);
        assert_eq!(rows[0].name, "Ignite TV - Test");
        assert_eq!(rows[0].address, v4(address));
        let (again, seen, handle) = receiver_at(&address.to_string(), script(vec![]), known);
        assert_eq!(again, address);
        service.connect(rows[0].address, Some(rows[0].name.clone()));
        assert!(wait(&mut service, |s| matches!(
            s.view().phase,
            Phase::Connected { .. }
        )));
        assert!(matches!(
            seen.recv_timeout(Duration::from_secs(5)).unwrap(),
            Seen::Authenticated { .. }
        ));

        // Turning the experiment off stops the session at once and hides everything.
        service.set_experiments(Experiments::default());
        assert!(!service.is_active() && !service.enabled());
        assert_eq!(service.view().phase, Phase::Idle);
        assert!(matches!(
            seen.recv_timeout(Duration::from_secs(5)).unwrap(),
            Seen::Bye
        ));
        handle.join().unwrap();
        service.connect(v4(address), None);
        assert!(!service.is_active(), "no connection while disabled");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tv_that_goes_away_mid_session_is_reported_once_and_never_blocks() {
        let dir = store("svc-drop");
        let (address, seen, handle) = receiver(
            Script {
                code: "111111",
                nav1: false,
                prove: true,
                hang_up: true,
                keys: vec![],
            },
            None,
        );
        let mut service = CastService::new(&dir, on());
        service.connect(v4(address), None);
        assert!(wait(&mut service, |s| matches!(
            s.view().phase,
            Phase::Pairing { .. }
        )));
        service.enter_code("111111");
        assert!(wait(&mut service, |s| matches!(
            s.view().phase,
            Phase::Connected { nav1: false, .. }
        )));
        let controller = service.controller_mut();
        controller.enter(reader());
        controller.set_display_owned(true);
        controller.publish(page(0));
        let _ = seen.recv_timeout(Duration::from_secs(5));
        handle.join().unwrap();
        assert!(wait(&mut service, |s| matches!(
            s.view().phase,
            Phase::Disconnected { .. }
        )));
        assert_eq!(
            service.take_dropped().as_deref(),
            Some("The connection to the TV ended.")
        );
        assert!(service.take_dropped().is_none(), "reported once");
        assert!(!service.is_active());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tv_that_is_not_there_fails_quietly() {
        let dir = store("svc-absent");
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        let mut service = CastService::new(&dir, on());
        service.connect(v4(address), None);
        assert!(wait(&mut service, |s| matches!(
            s.view().phase,
            Phase::Disconnected { .. }
        )));
        let Phase::Disconnected { reason } = service.view().phase else {
            unreachable!()
        };
        assert!(reason.contains("didn't answer"), "{reason}");
        assert!(
            service.take_dropped().is_none(),
            "never connected, nothing dropped"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovery_lists_receivers_and_cancels_when_asked() {
        // A receiver on a loopback address of the probed /24 (loopback allowed only in tests).
        let listener = TcpListener::bind("127.0.0.40:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let greeter = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let hello = header([
                ("proto", 1.into()),
                ("receiver", "0a".repeat(16).into()),
                ("name", "Den".into()),
                ("nonce", "0b".repeat(16).into()),
                ("max_width", 1920.into()),
                ("max_height", 1080.into()),
                ("max_body", (p::MAX_BODY as i64).into()),
                ("formats", serde_json::json!(["png"])),
            ]);
            write(&mut sock, Kind::Hello, hello, None);
        });
        let dir = store("svc-discover");
        let mut service = CastService::new(&dir, on()).with_port(port);
        service.refresh_from(Some(std::net::Ipv4Addr::new(127, 0, 0, 41)));
        assert!(service.is_discovering());
        assert!(wait(&mut service, |s| !s.view().rows.is_empty()));
        let rows = service.view().rows;
        assert_eq!(rows[0].name, "Den");
        assert!(rows[0].found && !rows[0].paired);
        assert_eq!(
            rows[0].address,
            SocketAddrV4::new([127, 0, 0, 40].into(), port)
        );
        service.cancel_discovery();
        assert!(!service.is_discovering());
        greeter.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
