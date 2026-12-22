use axion_engine::{RenderSnapshot, Terminal, TerminalConfig};
use axion_terminal::{
    pty::PtyChild,
    selection::{GridPoint, Selection},
};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn terminal() -> Terminal {
    Terminal::new(TerminalConfig {
        cols: 8,
        rows: 4,
        scrollback: 3,
    })
}

fn sweep(round: usize) -> Vec<u8> {
    let mut bytes = vec![];
    for i in 0..4110 {
        write!(bytes, "\x1b[H\x1b[48;2;220;{};{}m ", i / 256, i % 256).unwrap();
    }
    write!(
        bytes,
        "\x1b[0m\x1b[2J\x1b[H\x1b[48;2;{round};241;129m     \x1b[0m"
    )
    .unwrap();
    bytes
}

#[test]
fn old_snapshots_do_not_alias_remapped_styles() {
    let mut t = terminal();
    let mut held = vec![];
    for round in 1..=12 {
        t.advance_bytes(b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\n");
        t.resize(8 + round % 2, 4);
        assert!(t.scrollback_len() > 0);
        // CSI 2J only compacts on an empty history. Explicitly evict the
        // remaining lines so every iteration really tests a renumbering.
        t.advance_bytes(b"\x1b[3J");
        let before = t.state.styles.snapshot().id_epoch();
        t.advance_bytes(&sweep(round));
        assert_ne!(before, t.state.styles.snapshot().id_epoch());
        let mut s = RenderSnapshot::default();
        t.snapshot_into(&mut s, 0);
        let epoch = s.styles.id_epoch();
        assert_ne!(epoch, t.state.styles.clone().snapshot().id_epoch());
        t.advance_bytes(b"\x1b[38;2;11;2;42mx");
        assert_eq!(epoch, t.state.styles.snapshot().id_epoch());
        held.push(s);
    }
    drop(t);
    for (i, s) in held.iter().enumerate() {
        assert_eq!(
            s.style(s.cell(0, 0)).bg.as_rgb(),
            Some(((i + 1) as u8, 241, 129))
        );
        for older in &held[..i] {
            assert_ne!(older.styles.id_epoch(), s.styles.id_epoch());
        }
    }
}

#[test]
fn selecting_only_spacer_copies_wide_character() {
    let mut t = terminal();
    t.advance_bytes("中".as_bytes());
    let mut s = RenderSnapshot::default();
    t.snapshot_into(&mut s, 0);
    let at = GridPoint { col: 1, row: 0 };
    assert_eq!(
        Selection {
            start: at,
            end: at,
            active: false
        }
        .extract_text(&s),
        "中"
    );
}

fn read_until(p: &PtyChild, marker: &[u8]) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut data = vec![];
    while Instant::now() < deadline {
        let mut buf = [0; 1024];
        match p.read_nonblock(&mut buf).unwrap() {
            Some(0) => break,
            Some(n) => data.extend_from_slice(&buf[..n]),
            None => std::thread::sleep(Duration::from_millis(2)),
        }
        if data.ends_with(marker) {
            return data;
        }
    }
    panic!("missing marker after {} bytes", data.len());
}

#[test]
fn pty_backpressure_keeps_order_and_paste_terminator() {
    let code="import os,tty,time\ntty.setraw(0); os.write(1,b'R');time.sleep(.12)\nb=bytearray()\nwhile len(b)<1048582:b.extend(os.read(0,65536))\nos.write(1,b'OK' if b==b'A'*1048576+b'\\033[201~' else b'BAD')";
    let p = PtyChild::spawn(
        &["python3".into(), "-c".into(), code.into()],
        80,
        24,
        800,
        600,
    )
    .unwrap();
    assert_eq!(read_until(&p, b"R"), b"R");
    p.write_all_nonblock(&vec![65; 1048576]).unwrap();
    p.write_all_nonblock(b"\x1b[201~").unwrap();
    assert_eq!(read_until(&p, b"OK"), b"OK");
}

#[test]
fn child_exit_is_cached_and_slave_hangup_is_eof() {
    for command in ["exit 7", "exec 0<&- 1>&- 2>&-; sleep .1; exit 7"] {
        let p = PtyChild::spawn(
            &["/bin/sh".into(), "-c".into(), command.into()],
            8,
            4,
            80,
            40,
        )
        .unwrap();
        let limit = Instant::now() + Duration::from_secs(2);
        while p.read_nonblock(&mut [0; 16]).unwrap() != Some(0) {
            assert!(Instant::now() < limit);
            std::thread::sleep(Duration::from_millis(2));
        }
        while p.try_wait().is_none() {
            assert!(Instant::now() < limit);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(p.try_wait(), Some(7));
    }
}

fn run(backend: &str, args: &[&str]) -> serde_json::Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_axion-terminal"))
        .args(["--renderer", backend])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("timeout on {backend}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
#[ignore = "requires Wayland, GLES and installed terminal fonts"]
fn gc_pixels_and_wallpaper_lifecycle() {
    let root = std::env::temp_dir().join(format!("axion-lifecycle-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let vt = root.join("gc.vt");
    let mut red = b"\x1b[?25l\x1b[H\x1b[48;2;200;20;10m     \x1b[0m".to_vec();
    let green = sweep(3);
    red.resize(green.len(), 0);
    red.extend(&green);
    std::fs::write(&vt, red).unwrap();
    let png = root.join("screen.png");
    let wall = root.join("wall.png");
    image::RgbaImage::from_pixel(2048, 2048, image::Rgba([70, 120, 190, 255]))
        .save(&wall)
        .unwrap();
    for b in ["shm", "gles"] {
        run(
            b,
            &[
                "--mode",
                "replay",
                "--frames",
                "2",
                "--chunk-bytes",
                &green.len().to_string(),
                "--payload",
                vt.to_str().unwrap(),
                "--screenshot",
                png.to_str().unwrap(),
            ],
        );
        let im = image::open(&png).unwrap().to_rgb8();
        assert_eq!(im.get_pixel(1, 1).0, [3, 241, 129]);
        for (command, path, sync) in [
            ("exit 0", &wall, false),
            ("printf A; sleep .015", &wall, false),
            ("printf A; sleep .4", &wall, false),
            ("printf A", &wall, true),
            ("printf A", &vt, false),
        ] {
            let path: &Path = path;
            let mut args = vec![
                "--mode",
                "pty",
                "--exit-on-eof",
                "--wait-bg",
                "--cmd",
                command,
                "--bg",
                path.to_str().unwrap(),
            ];
            if sync {
                args.push("--bg-sync");
            }
            let d = run(b, &args);
            assert_eq!(d["bg_uploaded_ms"].is_number(), path == wall);
            assert!(d["frames"].as_u64().unwrap() < 10);
        }
        let d = run(
            b,
            &[
                "--mode",
                "pty",
                "--exit-on-eof",
                "--cmd",
                "printf '\\033[;2r\\033[2S'",
            ],
        );
        assert_eq!(d["pty_bytes"], 9);
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn sync_output_does_not_consume_unfinished_generation() {
    let b = axion_terminal::sync::TerminalBridge::new(terminal());
    let mut snap = RenderSnapshot::default();
    b.feed_bytes(b"\x1b[?2026hA", 1);
    assert!(b.try_pull_snapshot(&mut snap, 0, 5000).is_none());
    assert_eq!(
        b.dirty_updates.load(std::sync::atomic::Ordering::Acquire),
        1
    );
    b.feed_bytes(b"B\x1b[?2026l", 2);
    assert!(b.try_pull_snapshot(&mut snap, 0, 5000).is_some());
    assert_eq!(snap.cell(0, 1).inline_char(), Some('B'));
}

#[test]
fn sync_deadline_restarts_when_two_batches_share_one_read() {
    use std::sync::atomic::Ordering;
    let b = axion_terminal::sync::TerminalBridge::new(terminal());
    b.feed_bytes(b"\x1b[?2026hA", 1);
    b.sync_started_ns.store(0, Ordering::Release);
    b.feed_bytes(b"\x1b[?2026l\x1b[?2026hB", 2);
    assert!(b
        .try_pull_snapshot(&mut RenderSnapshot::default(), 0, 1000)
        .is_none());
}

#[test]
fn undelivered_pty_suffix_is_an_error_on_shutdown() {
    let code = "import os,tty,time\ntty.setraw(0);os.write(1,b'R');time.sleep(2)";
    let p = PtyChild::spawn(
        &["python3".into(), "-c".into(), code.into()],
        80,
        24,
        800,
        600,
    )
    .unwrap();
    assert_eq!(read_until(&p, b"R"), b"R");
    p.write_all_nonblock(&vec![65; 1048576]).unwrap();
    assert!(p.finish_writer().is_err());
}

#[test]
fn first_dirty_chunk_after_watchdog_wakes_without_esu() {
    let b = axion_terminal::sync::TerminalBridge::new(terminal());
    let ready = || {
        let mut fd = libc::pollfd { fd:b.notifier.raw_fd(),events:libc::POLLIN,revents:0 };
        unsafe { libc::poll(&mut fd, 1, 0) == 1 }
    };
    b.feed_bytes(b"\x1b[?2026hA", 1);
    assert!(ready());
    b.notifier.drain();
    b.feed_bytes(b"B", 2);
    assert!(!ready());
    let mut snap = RenderSnapshot::default();
    b.pull_snapshot(&mut snap, 0);
    b.feed_bytes(b"C", 3);
    assert!(ready());
    b.pull_snapshot(&mut snap, 0);
    assert_eq!(snap.cell(0, 2).inline_char(), Some('C'));
    b.feed_bytes(b"\x1b[?2026l", 4);
    assert!(ready());
}
