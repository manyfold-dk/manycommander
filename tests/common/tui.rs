//! Drives the manycommander binary on a pty and reads its screen through `vt100`.
#![allow(dead_code)]

use rustix::io::ioctl_fionbio;
use rustix::termios::{LocalModes, OptionalActions, Termios, tcgetattr, tcsetattr};
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// A process on a pty of its own, as the leader of a new session with that pty as its
/// controlling terminal. Dropping it kills the process and reaps it. The benchmarks use it
/// too (`benches/driver.rs`).
pub struct PtyChild {
    child: Child,
    pty: pty_process::blocking::Pty,
}

impl PtyChild {
    /// Starts `cmd` in a `cols`x`rows` terminal. Echo is off, so what a test types never
    /// comes back as output.
    pub fn spawn(cmd: Command, cols: u16, rows: u16) -> PtyChild {
        // One at a time: pty-process opens the pty before it marks it close-on-exec. A child
        // that another test starts in between would hold this terminal open, and closing it
        // here would no longer hang it up.
        static SPAWN: Mutex<()> = Mutex::new(());
        let _one = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
        let (pty, pts) = pty_process::blocking::open().expect("open a pty");
        let mut modes = tcgetattr(&pty).expect("read the pty's modes");
        modes.local_modes.remove(LocalModes::ECHO);
        tcsetattr(&pty, OptionalActions::Now, &modes).expect("turn the pty's echo off");
        pty.resize(pty_process::Size::new(rows, cols))
            .expect("size the pty");
        let child = pty_process::blocking::Command::from(cmd)
            .spawn(pts)
            .expect("spawn on the pty");
        PtyChild { child, pty }
    }

    pub fn pid(&self) -> i32 {
        self.child.id().cast_signed()
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        self.pty
            .resize(pty_process::Size::new(rows, cols))
            .expect("resize the pty");
    }

    pub fn modes(&self) -> Termios {
        tcgetattr(&self.pty).expect("read the pty's modes")
    }

    /// Reads what is there and never waits. 0: nothing is there, or no process has the
    /// terminal open any more.
    pub fn try_read(&mut self, buf: &mut [u8]) -> usize {
        ioctl_fionbio(&self.pty, true).expect("make the pty non-blocking");
        let n = self.pty.read(buf).unwrap_or(0);
        // Writes wait for room.
        ioctl_fionbio(&self.pty, false).expect("make the pty blocking");
        n
    }

    pub fn write(&mut self, b: &[u8]) -> std::io::Result<()> {
        self.pty.write_all(b)
    }

    /// The exit status, once the process has ended.
    pub fn ended(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for PtyChild {
    fn drop(&mut self) {
        self.kill();
    }
}

pub struct Tui {
    s: PtyChild,
    pub parser: vt100::Parser,
    pub raw: Vec<u8>,
    answered_da1: bool,
    answered_dsr: usize,
    /// Answer the kitty keyboard-protocol query as a terminal that supports it.
    pub kitty: bool,
    /// How the terminal answers the startup probe's other queries (TDR-3 4.2).
    pub term: Term,
}

/// What the terminal answers to the startup probe (TDR-3 4.2), besides the keyboard protocol.
#[derive(Clone, Copy, Debug, Default)]
pub struct Term {
    /// Answer the kitty graphics query with `OK`.
    pub graphics: bool,
    /// List `4` (sixel) in DA1.
    pub sixel: bool,
    /// Answer `CSI 16 t` with this cell size in pixels, `(width, height)`.
    pub cell: Option<(u16, u16)>,
    /// Answer nothing at all.
    pub silent: bool,
}

pub const F10: &[u8] = b"\x1b[21~";
pub const F5: &[u8] = b"\x1b[15~";
pub const F3: &[u8] = b"\x1b[13~";
pub const SHIFT_F8: &[u8] = b"\x1b[19;2~";
pub const ESC: &[u8] = b"\x1b";
pub const ENTER: &[u8] = b"\r";
pub const DOWN: &[u8] = b"\x1b[B";
pub const ALT_ENTER: &[u8] = b"\x1b\r";
/// Gives the command line the focus; typing goes to the quick filter without it.
pub const CTRL_E: &[u8] = b"\x05";

impl Tui {
    /// Starts the binary with `args`, `HOME` at `home`, in a `cols`x`rows` terminal.
    pub fn spawn(args: &[&str], home: &Path, env: &[(&str, &str)], cols: u16, rows: u16) -> Tui {
        Tui::spawn_opts(args, home, env, cols, rows, false)
    }

    /// `kitty`: the terminal reports kitty keyboard-protocol support.
    pub fn spawn_opts(
        args: &[&str],
        home: &Path,
        env: &[(&str, &str)],
        cols: u16,
        rows: u16,
        kitty: bool,
    ) -> Tui {
        Tui::spawn_term(args, home, env, cols, rows, kitty, Term::default())
    }

    /// `term`: how the terminal answers the startup probe. Unless it is silent, the probe is
    /// answered as soon as its query arrives, as a terminal does, well within its 100 ms
    /// deadline (V-6).
    pub fn spawn_term(
        args: &[&str],
        home: &Path,
        env: &[(&str, &str)],
        cols: u16,
        rows: u16,
        kitty: bool,
        term: Term,
    ) -> Tui {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_manycommander"));
        cmd.args(args);
        Tui::spawn_cmd(cmd, home, env, cols, rows, kitty, term)
    }

    /// [`Tui::spawn`] as a foreground job of a shell with job control, the way a terminal
    /// user starts it: manycommander leads its own process group, whose parent shell is in
    /// the same session. Started directly, manycommander's group is orphaned, and the kernel
    /// discards the `SIGTSTP` that a `Ctrl+Z` on the terminal sends to it. [`Tui::pid`] is
    /// the shell's; it exits with manycommander's status.
    pub fn spawn_job(
        args: &[&str],
        home: &Path,
        env: &[(&str, &str)],
        cols: u16,
        rows: u16,
    ) -> Tui {
        // bash, not /bin/sh: the job control of `set -m` in a non-interactive shell is what
        // this needs, and dash (/bin/sh on Debian and Ubuntu runners) differs there. The
        // trailing `exit` keeps bash from running "$@" in place with `exec`, which would leave
        // manycommander as the session leader's group, an orphaned one.
        let cmd = Tui::shell("bash", "set -m; \"$@\"; exit $?", args);
        Tui::spawn_cmd(cmd, home, env, cols, rows, false, Term::default())
    }

    /// [`Tui::spawn`] in a 100x30 terminal through `/bin/sh -c script`, with the binary and
    /// `args` as `"$@"`.
    pub fn spawn_sh(
        script: &str,
        args: &[&str],
        home: &Path,
        env: &[(&str, &str)],
        term: Term,
    ) -> Tui {
        Tui::spawn_cmd(Tui::sh(script, args), home, env, 100, 30, false, term)
    }

    fn sh(script: &str, args: &[&str]) -> Command {
        Tui::shell("/bin/sh", script, args)
    }

    fn shell(program: &str, script: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(program);
        cmd.args(["-c", script, "sh", env!("CARGO_BIN_EXE_manycommander")])
            .args(args);
        cmd
    }

    fn spawn_cmd(
        mut cmd: Command,
        home: &Path,
        env: &[(&str, &str)],
        cols: u16,
        rows: u16,
        kitty: bool,
        term: Term,
    ) -> Tui {
        cmd.env_clear()
            .env("HOME", home)
            .env("PATH", no_desktop_path())
            .env("TERM", "xterm-256color")
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("SHELL", "/bin/sh")
            .current_dir(home);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut t = Tui {
            s: PtyChild::spawn(cmd, cols, rows),
            parser: vt100::Parser::new(cells(rows), cells(cols), 0),
            raw: Vec::new(),
            answered_da1: false,
            answered_dsr: 0,
            kitty,
            term,
        };
        if !term.silent {
            let end = Instant::now() + Duration::from_secs(5);
            while !t.answered_da1 && Instant::now() < end {
                t.pump();
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        t
    }

    /// Resizes the pty (the kernel sends SIGWINCH to the foreground process group) and
    /// the screen model, as a terminal window going fullscreen does.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.pump();
        self.s.resize(cols, rows);
        self.parser.screen_mut().set_size(cells(rows), cells(cols));
    }

    /// Whether the pty is in canonical (line) mode, as a shell leaves it; raw mode turns
    /// that off.
    pub fn canonical(&self) -> bool {
        self.s.modes().local_modes.contains(LocalModes::ICANON)
    }

    pub fn pid(&self) -> i32 {
        self.s.pid()
    }

    /// For [`Tui::spawn_job`]: whether manycommander runs as a job of its shell, leading its
    /// own process group. Otherwise its group is orphaned, and the kernel discards the stop
    /// signals sent to it, so a test of `Ctrl+Z` would prove nothing.
    pub fn job_control(&self) -> bool {
        fn pgrp(pid: &str) -> Option<i32> {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // After "pid (comm)": state, ppid, pgrp, ...
            stat.rsplit_once(')')?
                .1
                .split_whitespace()
                .nth(2)?
                .parse()
                .ok()
        }
        let shell = self.pid().to_string();
        let Ok(children) = std::fs::read_to_string(format!("/proc/{shell}/task/{shell}/children"))
        else {
            return false;
        };
        let Some(mc) = children.split_whitespace().next() else {
            return false;
        };
        pgrp(mc).is_some() && pgrp(mc) == mc.parse().ok() && pgrp(mc) != pgrp(&shell)
    }

    /// Reads what is available and feeds the screen model.
    pub fn pump(&mut self) {
        let mut buf = [0u8; 65536];
        loop {
            match self.s.try_read(&mut buf) {
                0 => break,
                n => {
                    self.raw.extend_from_slice(&buf[..n]);
                    self.parser.process(&buf[..n]);
                }
            }
        }
        // Answer the startup probe (graphics, cell size, keyboard protocol, then DA1) and
        // cursor position reports, as a terminal would.
        if !self.answered_da1 && !self.term.silent && self.raw.windows(3).any(|w| w == b"\x1b[c") {
            self.answered_da1 = true;
            let mut reply = Vec::new();
            if self.term.graphics
                && let Some(id) = graphics_query_id(&self.raw)
            {
                reply.extend_from_slice(format!("\x1b_Gi={id};OK\x1b\\").as_bytes());
            }
            if let Some((w, h)) = self.term.cell
                && self.raw.windows(5).any(|x| x == b"\x1b[16t")
            {
                reply.extend_from_slice(format!("\x1b[6;{h};{w}t").as_bytes());
            }
            if self.kitty {
                reply.extend_from_slice(b"\x1b[?0u");
            }
            if self.term.sixel {
                reply.extend_from_slice(b"\x1b[?62;4;22c");
            } else {
                reply.extend_from_slice(b"\x1b[?62;22c");
            }
            self.send(&reply);
        }
        let dsr = self.raw.windows(4).filter(|w| *w == b"\x1b[6n").count();
        while self.answered_dsr < dsr {
            self.answered_dsr += 1;
            let (r, c) = self.parser.screen().cursor_position();
            let reply = format!("\x1b[{};{}R", r + 1, c + 1);
            self.send(reply.as_bytes());
        }
    }

    pub fn screen(&self) -> String {
        self.parser.screen().contents()
    }

    pub fn wait_for(&mut self, what: &str, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            self.pump();
            if self.screen().contains(what) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    pub fn wait_until(&mut self, timeout: Duration, mut f: impl FnMut(&mut Tui) -> bool) -> bool {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            self.pump();
            if f(self) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    pub fn send(&mut self, b: &[u8]) {
        self.s.write(b).unwrap();
    }

    /// Sends keys one event at a time, so escape sequences are not merged.
    pub fn keys(&mut self, seq: &[&[u8]]) {
        for k in seq {
            self.send(k);
            std::thread::sleep(Duration::from_millis(30));
            self.pump();
        }
    }

    pub fn signal(&self, sig: rustix::process::Signal) {
        let pid = rustix::process::Pid::from_raw(self.pid()).unwrap();
        rustix::process::kill_process(pid, sig).unwrap();
    }

    /// The process state letter from `/proc/<pid>/stat` (`T` = stopped).
    pub fn state(&self) -> Option<char> {
        let s = std::fs::read_to_string(format!("/proc/{}/stat", self.pid())).ok()?;
        let after = s.rsplit_once(')')?.1;
        after.trim_start().chars().next()
    }

    /// Waits for the process to exit; returns its exit code (or `128 + signal`).
    pub fn wait_exit(&mut self, timeout: Duration) -> Option<i32> {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            self.pump();
            if let Some(status) = self.s.ended() {
                self.pump();
                return status.code().or(status.signal().map(|s| 128 + s));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    /// Whether the raw output after the last `\x1b[?1049h` leaves the alternate screen.
    pub fn restored(&self) -> bool {
        let enter = find_last(&self.raw, b"\x1b[?1049h");
        let leave = find_last(&self.raw, b"\x1b[?1049l");
        matches!((enter, leave), (Some(e), Some(l)) if l > e)
    }
}

/// A screen dimension for `vt100`, which takes at least one cell each way.
fn cells(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).expect("a terminal of at least one cell each way")
}

/// `PATH` with a no-op `gio` and `xdg-open` first: a test never opens anything on the
/// desktop.
pub fn no_desktop_path() -> std::ffi::OsString {
    let dir = std::env::temp_dir().join(format!("mc-test-stub-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["gio", "xdg-open"] {
        let stub = dir.join(name);
        if !stub.exists() {
            let tmp = dir.join(format!("{name}.{:?}", std::thread::current().id()));
            std::fs::write(&tmp, "#!/bin/sh\nexit 0\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _ = std::fs::rename(&tmp, &stub);
        }
    }
    let mut p = dir.into_os_string();
    p.push(":");
    p.push(std::env::var_os("PATH").unwrap_or_default());
    p
}

/// The image id of the probe's kitty graphics query (`_Gi=<id>,`), plain or inside tmux's
/// passthrough.
pub fn graphics_query_id(raw: &[u8]) -> Option<u32> {
    let at = raw.windows(4).position(|w| w == b"_Gi=")? + 4;
    let digits: Vec<u8> = raw[at..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .copied()
        .collect();
    std::str::from_utf8(&digits).ok()?.parse().ok()
}

pub fn find_last(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).rposition(|w| w == needle)
}
