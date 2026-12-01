//! Dictate prompts into herdr agents by voice.
//!
//! Usage: voice [start|daemon|dictate|listen|waybar|view <file>|transcribe <file.wav>...]
//!
//! Saying "yoho" on its own, or `voice dictate` (bound to a sway key), starts
//! dictation into the herdr pane that is focused at that moment. While dictating, every utterance is
//! transcribed by whisper.cpp and typed into the agent's input box with
//! `herdr pane send-text`, so you read it on screen as you go. An utterance
//! that is only a meta command is carried out instead of typed:
//!
//!   "scratch that" / "delete last sentence"   remove the last utterance
//!   "start over"                              remove everything typed
//!   "new line"                                a line break in the prompt
//!   "... yoho"                                type what came before, submit
//!   "yoho" with nothing dictated              stop without submitting
//!   "stop dictation"                          stop, leave the text
//!   "cancel dictation"                        stop, remove the text
//!
//! and, as the first thing said, to move before dictating:
//!
//!   "switch to <name>" / "go to <name>"       a herdr agent ("scribecut sway")
//!                                             or a sway workspace ("slack")
//!   "next" / "next waiting"                   the next agent that wants you
//!
//!   "read reply" / "read it"                  read the agent's last reply aloud
//!                                             ("stop" stops it); dictation goes
//!                                             on afterwards, for your answer
//!   "show reply"                              open it in a floating viewer:
//!                                             "page down", "page up", "top",
//!                                             "bottom", "close" (or the keys)
//!
//! Landing on an agent keeps the dictation going, into that agent; landing on
//! a workspace, or nowhere (no such name, or more than one), ends it.
//!
//! The wake word: while idle the daemon keeps the mic open and transcribes
//! every short utterance (up to 3 s; longer speech is never transcribed),
//! starting dictation when one is nothing but "yoho". It does not listen while
//! another app has the mic -- a Meet call, a huddle -- and `voice listen`
//! pauses and resumes it. Audio never leaves the machine and is not kept.
//!
//! `voice start` (run by sway at login) starts the daemon; `voice dictate`
//! also starts it on demand. It keeps the model loaded so dictation starts at
//! once. VOICE_WAKE=0 turns the wake word off: the mic is then only open while
//! dictating.
//!
//! The model is ~/.local/share/voice/models/$VOICE_MODEL (default
//! ggml-small.en-q5_1.bin) -- see bin/voice-setup.

use regex::Regex;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use std::{env, fs, thread};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

const RATE: usize = 16_000;
const FRAME: usize = RATE * 30 / 1000; // webrtc VAD takes 10, 20 or 30 ms frames
const PREROLL: usize = 10; // frames kept from before speech is detected
const START: usize = 5; // voiced frames in a row that start an utterance
const HANGOVER: usize = 27; // ~800 ms of silence ends it
const MAX_LEN: usize = 30 * RATE; // whisper's window
const PARTIAL_EVERY: usize = 25; // frames (~750 ms) between live transcripts while speaking
const IDLE: Duration = Duration::from_secs(60); // silence that ends dictation

// Biases whisper towards the words this is used with -- the submit word above all.
const PROMPT: &str = "Yoho. Claude, herdr, sway, waybar, PR, TimescaleDB.";

// U+F130 fa-microphone, U+F131 fa-microphone-slash.
const MIC: &str = "\u{f130}";
const MIC_OFF: &str = "\u{f131}";
// U+F028 fa-volume-up, U+F06E fa-eye: reading a reply aloud, showing it.
const SPEAKER: &str = "\u{f028}";
const EYE: &str = "\u{f06e}";

fn runtime_dir() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
}

fn socket_path() -> PathBuf {
    runtime_dir().join("voice.sock")
}

fn state_path() -> PathBuf {
    runtime_dir().join("voice.json")
}

fn model_path() -> PathBuf {
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let name = env::var("VOICE_MODEL").unwrap_or_else(|_| "ggml-small.en-q5_1.bin".into());
    home.join(".local/share/voice/models").join(name)
}

fn notify(summary: &str, body: &str) {
    let _ = Command::new("notify-send")
        .args(["-a", "voice", "-u", "low", "-h", "string:x-dunst-stack-tag:voice", summary, body])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

// --- meta commands ------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum Heard {
    Text(String),
    Submit(String), // text before the submit word, possibly empty
    Scratch,
    Clear,
    NewLine,
    Stop,
    Cancel,
    Goto(String, bool), // "switch to <name>"; true when said without "to"
    Next,         // "next waiting"
    Read,         // "read reply": the agent's last reply, aloud
    Show,         // "show reply": the same, in a viewer
    Nothing,
}

// Commands, only as the first thing said in a dictation (see the daemon):
// later in a prompt, "go to the logs" is just words.
// "to" is optional, and whisper sometimes hears "switch to" as "sway": a
// sentence without it that names nothing is typed as text after all.
static GOTO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:switch|sway|go|jump|change|move)(?: over| back)?( to)? (.+)$").unwrap()
});
static NEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:go to |switch to )?(?:the )?next(?: one| waiting| agent| session| ready)?$").unwrap()
});

static READ: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:read|say) (?:me )?(?:out )?(?:the |its |that )?(?:last )?(?:reply|answer|response|it|that)(?: out)?(?: loud| aloud| to me)?$").unwrap()
});
static SHOW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:show|open|view) (?:me )?(?:the |its )?(?:last )?(?:reply|answer|response)$").unwrap()
});
// While a reply is read aloud the mic hears it too, so what comes in is the
// reply mixed with you: "stop" anywhere in it counts.
static STOP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:stop|quiet|enough|shut up|be quiet)\b").unwrap());

// What the viewer understands, as the key it stands for.
fn view_cmd(text: &str) -> Option<&'static str> {
    let norm = normalize(&NOISE.replace_all(text, " "));
    let norm = norm.trim_start_matches("go ").trim_start_matches("to ").trim_start_matches("the ");
    Some(match norm {
        "page down" | "next page" | "down" | "scroll down" | "more" | "next" | "continue" | "page" => "down",
        "page up" | "previous page" | "up" | "scroll up" | "back" | "previous" => "up",
        "top" | "start" | "beginning" | "first page" => "top",
        "bottom" | "end" | "last page" => "end",
        "close" | "close it" | "close that" | "close reply" | "close the reply" | "done" | "quit" | "exit"
        | "yoho" | "yo ho" => "close",
        _ => return None,
    })
}

// The whole utterance must be the wake word, so it is not set off by "yoho"
// in the middle of a conversation. Whisper writes it a few ways.
static WAKE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(hey |ok )?((yo|yoo|your) ?(ho|hoe|hope|home|who|hoo) ?)+$").unwrap());

fn is_wake(text: &str) -> bool {
    WAKE.is_match(&normalize(&NOISE.replace_all(text, " ")))
}

static SUBMIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:[\s,.!?-]*\byoo?[\s,-]*hoo?\b)+[\s,.!?]*$").unwrap());
// Whisper's way of saying it heard no words: [BLANK_AUDIO], (music), ...
// Also mixed in with words: "[ Inaudible ] Yo ho. [ Inaudible ]".
static NOISE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*[\[(*][^\])*]*[\])*]\s*").unwrap());

fn normalize(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// "Switch to slack. Yo-ho." -> ["Switch to slack.", "Yo-ho."]: split after
// . ! ? followed by a space.
fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut prev = ' ';
    for (i, c) in text.char_indices() {
        if c.is_whitespace() && matches!(prev, '.' | '!' | '?') {
            out.push(text[start..i].trim());
            start = i;
        }
        prev = c;
    }
    out.push(text[start..].trim());
    out.retain(|s| !s.is_empty());
    out
}

fn classify(text: &str) -> Heard {
    let text = NOISE.replace_all(text, " ");
    let text = text.trim();
    if text.is_empty() {
        return Heard::Nothing;
    }
    // An utterance that is only the wake word also submits -- including how
    // whisper sometimes hears it ("your hope").
    if is_wake(text) {
        return Heard::Submit(String::new());
    }
    if let Some(m) = SUBMIT.find(text) {
        return Heard::Submit(text[..m.start()].trim().to_string());
    }
    let norm = normalize(text);
    if NEXT.is_match(&norm) {
        return Heard::Next;
    }
    if READ.is_match(&norm) {
        return Heard::Read;
    }
    if SHOW.is_match(&norm) {
        return Heard::Show;
    }
    if let Some(c) = GOTO.captures(&norm) {
        return Heard::Goto(c[2].to_string(), c.get(1).is_none());
    }
    match norm.as_str() {
        "" => Heard::Nothing,
        "scratch that" | "delete that" | "delete last sentence" | "delete the last sentence" => Heard::Scratch,
        "start over" | "clear all" => Heard::Clear,
        "new line" | "newline" | "next line" | "new paragraph" => Heard::NewLine,
        "stop dictation" | "stop dictating" => Heard::Stop,
        "cancel dictation" | "cancel" => Heard::Cancel,
        _ => Heard::Text(text.to_string()),
    }
}

// --- herdr ----------------------------------------------------------------------

struct Target {
    pane: String,
    label: String,
}

fn herdr_json(args: &[&str]) -> serde_json::Value {
    Command::new("herdr")
        .args(args)
        .output()
        .ok()
        .and_then(|o| serde_json::from_slice(&o.stdout).ok())
        .unwrap_or_default()
}

// "workspace › tab", the label the $mod+g picker shows.
fn label_of(list: &str, key: &str, id: &str) -> String {
    herdr_json(&[list, "list"])["result"][format!("{list}s")]
        .as_array()
        .and_then(|a| a.iter().find(|x| x[key].as_str() == Some(id)))
        .and_then(|x| x["label"].as_str())
        .unwrap_or(id)
        .to_string()
}

fn focused_pane() -> Option<Target> {
    let v = herdr_json(&["pane", "list"]);
    // VOICE_PANE pins the target, for trying it out on a scratch pane.
    let want = env::var("VOICE_PANE").ok();
    let p = v["result"]["panes"].as_array()?.iter().find(|p| match &want {
        Some(id) => p["pane_id"].as_str() == Some(id),
        None => p["focused"] == true,
    })?;
    let ws = label_of("workspace", "workspace_id", p["workspace_id"].as_str().unwrap_or(""));
    let tab = label_of("tab", "tab_id", p["tab_id"].as_str().unwrap_or(""));
    Some(Target { pane: p["pane_id"].as_str()?.to_string(), label: format!("{ws} › {tab}") })
}

fn herdr(args: &[&str]) {
    match Command::new("herdr").args(args).output() {
        Ok(o) if o.status.success() => {}
        Ok(o) => eprintln!("voice: herdr {args:?}: {}", String::from_utf8_lossy(&o.stderr).trim()),
        Err(e) => eprintln!("voice: herdr: {e}"),
    }
}

fn send_text(pane: &str, text: &str) {
    herdr(&["pane", "send-text", pane, text]);
}

fn send_keys(pane: &str, key: &str, n: usize) {
    if n == 0 {
        return;
    }
    let mut args = vec!["pane", "send-keys", pane];
    args.extend(std::iter::repeat_n(key, n));
    herdr(&args);
}

// claude-sessions does the matching and the focusing, the same code the $mod+g
// picker uses. Its one line of output says where it landed: "agent <label>"
// for a herdr pane, anything else for a sway workspace or window.
fn navigate(args: &[&str], quiet: bool) -> Result<String, String> {
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let mut cmd = Command::new(home.join(".local/bin/claude-sessions"));
    if quiet {
        cmd.env("CLAUDE_SESSIONS_QUIET", "1");
    }
    let o = cmd
        .args(args)
        .output()
        .map_err(|e| format!("claude-sessions: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
    }
}

// --- replies -------------------------------------------------------------------------

// The reply as it should sound: no code (read out, it is noise), no tables, no
// markdown punctuation, links as their text.
fn speakable(md: &str) -> String {
    static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[([^\]]*)\]\([^)]*\)").unwrap());
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"https?://\S+").unwrap());
    static MARKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[*_`#>|]+").unwrap());
    let mut out = Vec::new();
    let (mut fence, mut table) = (false, false);
    for line in md.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            if !fence {
                out.push("(code)".to_string());
            }
            fence = !fence;
            continue;
        }
        if fence {
            continue;
        }
        if t.starts_with('|') {
            if !table {
                out.push("(a table)".to_string());
            }
            table = true;
            continue;
        }
        table = false;
        let t = t.trim_start_matches(['-', '+']).trim_start();
        let t = LINK.replace_all(t, "$1");
        let t = URL.replace_all(&t, "a link");
        let t = MARKS.replace_all(&t, "");
        let t = t.trim();
        if !t.is_empty() {
            // A line without its own full stop would run into the next one.
            let end = if t.ends_with(['.', '!', '?', ':', ';', ',']) { "" } else { "." };
            out.push(format!("{t}{end}"));
        }
    }
    out.join("\n")
}

// The piper voice, when bin/voice-setup has fetched one: ~/.local/share/voice/
// piper/$VOICE_PIPER (default en_US-lessac-medium).onnx, with its .onnx.json.
fn piper_voice() -> Option<(PathBuf, u64)> {
    let home = env::var_os("HOME").map(PathBuf::from)?;
    let name = env::var("VOICE_PIPER").unwrap_or_else(|_| "en_US-lessac-medium".into());
    let model = home.join(".local/share/voice/piper").join(format!("{name}.onnx"));
    let conf: serde_json::Value = serde_json::from_slice(&fs::read(model.with_extension("onnx.json")).ok()?).ok()?;
    let rate = conf["audio"]["sample_rate"].as_u64()?;
    (model.exists() && which("piper")).then_some((model, rate))
}

fn which(cmd: &str) -> bool {
    Command::new("sh").args(["-c", &format!("command -v {cmd}")]).stdout(Stdio::null()).status().is_ok_and(|s| s.success())
}

// Read aloud; the child lives as long as the speech. Piper (a natural voice,
// streamed line by line, so it starts within half a second) when it is set up,
// otherwise speech-dispatcher's espeak. Piper runs as its own process group, so
// stopping it stops the player too.
fn speak(text: &str) -> Option<Child> {
    use std::os::unix::process::CommandExt;
    let mut cmd = match piper_voice() {
        Some((model, rate)) => {
            // --length-scale below 1 speaks faster.
            let pace = env::var("VOICE_PIPER_PACE").unwrap_or_else(|_| "0.9".into());
            let mut c = Command::new("sh");
            c.args(["-c", r#"piper -m "$1" --length-scale "$2" --output-raw 2>/dev/null | pw-play --raw --rate "$3" --channels 1 --format s16 -"#, "sh"])
                .arg(model)
                .args([pace, rate.to_string()])
                .process_group(0);
            c
        }
        None => {
            let rate = env::var("VOICE_TTS_RATE").unwrap_or_else(|_| "20".into());
            let mut c = Command::new("spd-say");
            c.args(["-w", "-e", "-r", &rate]);
            c
        }
    };
    let mut c = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| notify("Voice", &format!("spd-say: {e}")))
        .ok()?;
    let _ = c.stdin.take()?.write_all(text.as_bytes()); // dropped: EOF
    Some(c)
}

fn stop_speaking(c: &mut Child) {
    // The piper pipeline is a process group (its pid is the group id); for
    // spd-say there is none, and -C cancels what it has queued.
    let _ = Command::new("kill").args(["-TERM", "--", &format!("-{}", c.id())]).stderr(Stdio::null()).status();
    let _ = Command::new("spd-say").arg("-C").status();
    let _ = c.kill();
    let _ = c.wait();
}

fn reply_path() -> PathBuf {
    runtime_dir().join("voice-reply.md")
}

fn view_socket() -> PathBuf {
    runtime_dir().join("voice-view.sock")
}

// A floating foot running `voice view` (see the sway config's for_window).
fn show(text: &str) -> Option<Child> {
    fs::write(reply_path(), text).ok()?;
    let exe = env::current_exe().ok()?;
    Command::new("foot")
        .args(["--app-id=voice-reply", "--window-size-chars=100x40"])
        .arg(exe)
        .arg("view")
        .arg(reply_path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| notify("Voice", &format!("foot: {e}")))
        .ok()
}

fn tell_viewer(key: &str) {
    if let Ok(mut s) = UnixStream::connect(view_socket()) {
        let _ = s.write_all(format!("{key}\n").as_bytes());
    }
}

// A pager in the terminal it runs in, driven by keys and, through its socket,
// by voice. less would do, but nothing can type into it from outside.
fn view(path: &str) -> Result<(), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let (tx, rx) = mpsc::channel::<String>();
    let sock = view_socket();
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).map_err(|e| format!("{}: {e}", sock.display()))?;
    let t = tx.clone();
    thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut line = String::new();
            if BufReader::new(&conn).read_line(&mut line).is_ok() {
                let _ = t.send(line.trim().to_string());
            }
        }
    });
    thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut b = [0u8; 16];
        while let Ok(n) = stdin.read(&mut b) {
            let key = match &b[..n] {
                b" " | b"f" | b"\x1b[6~" => "down",
                b"j" | b"\r" | b"\x1b[B" => "line-down",
                b"k" | b"\x1b[A" => "line-up",
                b"b" | b"\x1b[5~" => "up",
                b"g" | b"<" | b"\x1b[H" => "top",
                b"G" | b">" | b"\x1b[F" => "end",
                b"q" | b"\x1b" | b"\x03" => "close",
                [] => return, // the terminal went away; foot's SIGHUP ends us
                _ => continue,
            };
            if tx.send(key.into()).is_err() {
                return;
            }
        }
    });
    let tty = || fs::File::open("/dev/tty").map(Stdio::from).unwrap_or(Stdio::null());
    let _ = Command::new("stty").args(["raw", "-echo"]).stdin(tty()).status();
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b[?1049h\x1b[?25l");
    let mut top = 0usize;
    loop {
        let (rows, cols) = Command::new("stty")
            .arg("size")
            .stdin(tty())
            .output()
            .ok()
            .and_then(|o| {
                let s = String::from_utf8_lossy(&o.stdout).to_string();
                let mut it = s.split_whitespace().map(|x| x.parse::<usize>().ok());
                Some((it.next()??, it.next()??))
            })
            .unwrap_or((40, 100));
        let lines = wrap(&text, cols.max(20) - 1);
        let page = rows.saturating_sub(2).max(1);
        let last_top = lines.len().saturating_sub(page);
        top = top.min(last_top);
        let mut screen = String::from("\x1b[H\x1b[2J");
        for (s, style) in lines.iter().skip(top).take(page) {
            screen.push_str(&format!("{style}{s}\x1b[0m\r\n"));
        }
        let pct = if last_top == 0 { 100 } else { top * 100 / last_top };
        screen.push_str(&format!(
            "\x1b[{rows};1H\x1b[7m {pct:>3}%  space/b g/G q  ·  say \"page down\", \"page up\", \"close\" \x1b[0m"
        ));
        let _ = out.write_all(screen.as_bytes());
        let _ = out.flush();
        match rx.recv().as_deref() {
            Ok("down") => top = (top + page.saturating_sub(1).max(1)).min(last_top),
            Ok("up") => top = top.saturating_sub(page.saturating_sub(1).max(1)),
            Ok("line-down") => top = (top + 1).min(last_top),
            Ok("line-up") => top = top.saturating_sub(1),
            Ok("top") => top = 0,
            Ok("end") => top = last_top,
            Ok("close") | Err(_) => break,
            Ok(_) => {}
        }
    }
    let _ = write!(out, "\x1b[?25h\x1b[?1049l");
    let _ = out.flush();
    let _ = Command::new("stty").arg("sane").stdin(tty()).status();
    let _ = fs::remove_file(&sock);
    Ok(())
}

// Word-wrapped lines, each with its style: headings bold, code dimmed.
fn wrap(text: &str, width: usize) -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    let mut fence = false;
    for line in text.lines() {
        let fenced = line.trim_start().starts_with("```");
        let style = if fence || fenced {
            "\x1b[2m"
        } else if line.starts_with('#') {
            "\x1b[1m"
        } else {
            ""
        };
        if fenced {
            fence = !fence;
        }
        let mut cur = String::new();
        let mut n = 0;
        for word in line.split_inclusive(' ') {
            let w = word.chars().count();
            if n + w > width && n > 0 {
                out.push((std::mem::take(&mut cur), style));
                n = 0;
            }
            // A word longer than the line is cut where the line ends.
            for c in word.chars() {
                if n == width {
                    out.push((std::mem::take(&mut cur), style));
                    n = 0;
                }
                cur.push(c);
                n += 1;
            }
        }
        out.push((cur, style));
    }
    out
}

// --- audio ------------------------------------------------------------------------

enum Event {
    Toggle,
    Listen,
    Hearing(bool),                // the VAD says speech started / stopped
    Partial,                      // a snapshot of the speech so far is in the Live slot
    Utterance(Instant, Vec<i16>), // when the speech started, the samples
}

// While speech comes in, the recorder keeps the latest snapshot of it here, for
// the live transcript in the bar. One slot rather than a queue: when whisper is
// slower than the snapshots, the stale ones are skipped, and the slot is
// emptied when the utterance ends, so a late nudge never delays the real one.
type Live = Arc<Mutex<Option<(Instant, Vec<i16>)>>>;

// pw-record writes raw s16 mono at 16 kHz to stdout; the thread cuts it into
// utterances with the webrtc VAD and hands each one over with the moment it
// started, so speech from before a dictation began can be dropped.
fn record(tx: Sender<Event>, live: Live) -> std::io::Result<Child> {
    let mut child = Command::new("pw-record")
        // Named, so mic_in_use_elsewhere can tell this stream from a call.
        .args(["--rate", "16000", "--channels", "1", "--format", "s16", "-P", "{ application.name = voice }", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut out = child.stdout.take().unwrap();
    thread::spawn(move || {
        let mut vad = webrtc_vad::Vad::new_with_rate_and_mode(
            webrtc_vad::SampleRate::Rate16kHz,
            webrtc_vad::VadMode::Aggressive,
        );
        let mut bytes = vec![0u8; FRAME * 2];
        let mut pre: VecDeque<Vec<i16>> = VecDeque::new();
        let (mut speaking, mut run, mut silence, mut voiced) = (false, 0, 0, 0);
        let mut buf: Vec<i16> = Vec::new();
        let mut began = Instant::now();
        while out.read_exact(&mut bytes).is_ok() {
            let frame: Vec<i16> = bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
            let is_voice = vad.is_voice_segment(&frame).unwrap_or(false);
            if !speaking {
                run = if is_voice { run + 1 } else { 0 };
                pre.push_back(frame);
                if pre.len() > PREROLL {
                    pre.pop_front();
                }
                if run >= START {
                    speaking = true;
                    let _ = tx.send(Event::Hearing(true));
                    voiced = run;
                    silence = 0;
                    buf = pre.drain(..).flatten().collect();
                    began = Instant::now() - Duration::from_millis(30 * buf.len() as u64 / FRAME as u64);
                }
                continue;
            }
            buf.extend_from_slice(&frame);
            if is_voice {
                voiced += 1;
                silence = 0;
            } else {
                silence += 1;
            }
            if voiced >= 10 && silence == 0 && (buf.len() / FRAME) % PARTIAL_EVERY == 0 {
                *live.lock().unwrap() = Some((began, buf.clone()));
                let _ = tx.send(Event::Partial);
            }
            if silence >= HANGOVER || buf.len() >= MAX_LEN {
                *live.lock().unwrap() = None;
                // A cough or a door is a few voiced frames; a word is more.
                if voiced >= 10 && tx.send(Event::Utterance(began, std::mem::take(&mut buf))).is_err() {
                    return;
                }
                speaking = false;
                let _ = tx.send(Event::Hearing(false));
                run = 0;
                buf.clear();
            }
        }
    });
    Ok(child)
}

// Is anything besides us recording? Then it is a call, and the wake word stays
// out of it.
fn mic_in_use_elsewhere() -> bool {
    let Ok(o) = Command::new("pactl").args(["-f", "json", "list", "source-outputs"]).output() else {
        return false;
    };
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap_or_default();
    v.as_array().is_some_and(|a| {
        a.iter().any(|x| {
            let p = &x["properties"];
            p["application.name"].as_str() != Some("voice")
                && p["media.class"].as_str().is_none_or(|c| c.contains("Input"))
        })
    })
}

// The one pw-record, running while there is something to listen for.
struct Mic {
    child: Option<Child>,
    tx: Sender<Event>,
    live: Live,
}

impl Mic {
    fn set(&mut self, on: bool) {
        match (on, self.child.is_some()) {
            (true, false) => match record(self.tx.clone(), self.live.clone()) {
                Ok(c) => self.child = Some(c),
                Err(e) => notify("Voice", &format!("pw-record: {e}")),
            },
            (false, true) => {
                let mut c = self.child.take().unwrap();
                let _ = c.kill();
                let _ = c.wait();
            }
            _ => {}
        }
    }
}

const WAKE_MAX: usize = 3 * RATE; // longer than this is talk, not the wake word

// --- transcription ------------------------------------------------------------------

struct Stt {
    ctx: WhisperContext,
    threads: i32,
}

impl Stt {
    fn load() -> Result<Stt, String> {
        let path = model_path();
        let ctx = WhisperContext::new_with_params(
            path.to_str().ok_or("model path is not UTF-8")?,
            WhisperContextParameters::default(),
        )
        .map_err(|e| format!("{}: {e}", path.display()))?;
        let threads = env::var("VOICE_THREADS")
            .ok()
            .and_then(|t| t.parse().ok())
            // On the GPU the CPU threads only feed it: 4 is as fast as 8.
            .unwrap_or_else(|| if cfg!(feature = "vulkan") { 4 } else {
                thread::available_parallelism().map_or(4, |n| n.get().min(8) as i32)
            });
        Ok(Stt { ctx, threads })
    }

    fn transcribe(&self, pcm: &[i16]) -> Result<String, String> {
        let audio: Vec<f32> = pcm.iter().map(|&s| s as f32 / 32768.0).collect();
        let mut p = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        p.set_language(Some("en"));
        p.set_n_threads(self.threads);
        p.set_initial_prompt(PROMPT);
        p.set_no_context(true);
        p.set_single_segment(true);
        p.set_suppress_blank(true);
        // The encoder always works on a 30 s window (1500 frames of 20 ms), so a
        // 3 s utterance costs as much as a 30 s one. Shrinking the window to the
        // clip (plus a second) is what makes the larger models usable on a CPU.
        if env::var_os("VOICE_FULL_CTX").is_none() {
            let secs = pcm.len() as f32 / RATE as f32 + 1.0;
            p.set_audio_ctx(((secs * 50.0) as i32).clamp(64, 1500));
        }
        p.set_print_progress(false);
        p.set_print_realtime(false);
        p.set_print_special(false);
        p.set_print_timestamps(false);
        let mut state = self.ctx.create_state().map_err(|e| e.to_string())?;
        state.full(p, &audio).map_err(|e| e.to_string())?;
        let mut text = String::new();
        for seg in state.as_iter() {
            text.push_str(&seg.to_string());
        }
        Ok(text.trim().to_string())
    }
}

// --- the daemon -----------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Idle,
    Dictating,
    Busy,
    Reading, // a reply is read aloud
    Viewing, // a reply is open in the viewer
}

// Noise tags out, spaces collapsed: what is shown in the bar.
fn clean(text: &str) -> String {
    NOISE.replace_all(text, " ").split_whitespace().collect::<Vec<_>>().join(" ")
}

struct Ui {
    mode: Mode,
    listening: bool,
    label: String,
    last: String,
    hearing: bool,                    // speech is coming in right now
    said: Option<(String, Instant)>,  // what it heard, shown in the bar for SAY_FOR
    partial: String,                  // the live transcript of what is being said
}

const SAY_FOR: Duration = Duration::from_secs(6);

impl Ui {
    fn say(&mut self, text: &str) {
        let text = clean(text);
        if !text.is_empty() {
            self.said = Some((text, Instant::now()));
        }
    }

    // Called every second: drops what was said once it is old.
    fn expire(&mut self) {
        if self.said.as_ref().is_some_and(|(_, t)| t.elapsed() > SAY_FOR) {
            self.said = None;
            self.show();
        }
    }

    fn show(&self) {
        let mode = match self.mode {
            Mode::Idle => "idle",
            Mode::Dictating => "dictating",
            Mode::Busy => "busy",
            Mode::Reading => "reading",
            Mode::Viewing => "viewing",
        };
        let said = self.said.as_ref().map_or("", |(s, _)| s.as_str());
        let v = serde_json::json!({"mode": mode, "listening": self.listening, "label": self.label,
            "last": self.last, "hearing": self.hearing, "said": said, "partial": self.partial});
        let tmp = state_path().with_extension("tmp");
        if fs::write(&tmp, v.to_string()).is_ok() {
            let _ = fs::rename(&tmp, state_path());
        }
        let _ = Command::new("pkill").args(["-RTMIN+11", "-x", "waybar"]).status();
    }
}

struct Dictation {
    target: Target,
    typed: Vec<usize>, // characters typed per utterance, for "scratch that"
    since: Instant,
    heard_at: Instant,
    reader: Option<Child>, // spd-say, while a reply is read aloud
    viewer: Option<Child>, // the foot with the reply in it
}

// However a dictation ends -- "yoho", $mod+y, a switch away -- the reading
// stops and the viewer closes with it.
impl Drop for Dictation {
    fn drop(&mut self) {
        if let Some(c) = self.reader.as_mut() {
            stop_speaking(c);
        }
        if self.viewer.is_some() {
            tell_viewer("close");
        }
    }
}

impl Dictation {
    fn total(&self) -> usize {
        self.typed.iter().sum()
    }

    fn type_text(&mut self, text: &str) {
        let s = if self.typed.is_empty() { text.to_string() } else { format!(" {text}") };
        send_text(&self.target.pane, &s);
        self.typed.push(s.chars().count());
    }

    fn erase(&mut self, n: usize) {
        send_keys(&self.target.pane, "backspace", n);
    }
}

fn start_dictation(ui: &mut Ui) -> Option<Dictation> {
    let Some(target) = focused_pane() else {
        notify("Voice", "No focused herdr pane");
        return None;
    };
    ui.mode = Mode::Dictating;
    ui.label = target.label.clone();
    ui.last.clear();
    ui.show();
    let now = Instant::now();
    Some(Dictation { target, typed: Vec::new(), since: now, heard_at: now, reader: None, viewer: None })
}

fn daemon() -> Result<(), String> {
    let sock = socket_path();
    if UnixStream::connect(&sock).is_ok() {
        return Err("already running".into());
    }
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).map_err(|e| format!("{}: {e}", sock.display()))?;
    let wake = env::var("VOICE_WAKE").map_or(true, |v| v != "0");
    let mut ui = Ui {
        mode: Mode::Idle,
        listening: wake,
        label: String::new(),
        last: "loading the model…".into(),
        hearing: false,
        said: None,
        partial: String::new(),
    };
    ui.show();
    let stt = Stt::load()?;
    ui.last.clear();
    ui.show();

    let (tx, rx): (Sender<Event>, Receiver<Event>) = mpsc::channel();
    let ctl = tx.clone();
    thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut line = String::new();
            if BufReader::new(&conn).read_line(&mut line).is_ok() {
                let _ = match line.trim() {
                    "dictate" => ctl.send(Event::Toggle),
                    "listen" => ctl.send(Event::Listen),
                    _ => Ok(()), // "ping", from `voice start`
                };
            }
        }
    });

    let live: Live = Arc::default();
    let mut mic = Mic { child: None, tx: tx.clone(), live: live.clone() };
    let mut cur: Option<Dictation> = None;
    loop {
        mic.set(cur.is_some() || ui.listening);
        let ev = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(ev) => ev,
            Err(RecvTimeoutError::Timeout) => {
                ui.expire();
                if let Some(d) = cur.as_mut() {
                    // The reading or the viewer is over: back to dictating, and
                    // what the mic caught of the speech is dropped.
                    let read = d.reader.as_mut().is_some_and(|c| !matches!(c.try_wait(), Ok(None)));
                    let viewed = d.viewer.as_mut().is_some_and(|c| !matches!(c.try_wait(), Ok(None)));
                    if read || viewed {
                        if read {
                            d.reader = None;
                        }
                        if viewed {
                            d.viewer = None;
                        }
                        d.since = Instant::now();
                        d.heard_at = Instant::now();
                        ui.mode = Mode::Dictating;
                        ui.last = format!("dictating into {} again", d.target.label);
                        ui.show();
                    }
                }
                if cur.as_ref().is_some_and(|d| d.reader.is_none() && d.viewer.is_none() && d.heard_at.elapsed() > IDLE) {
                    cur = None;
                    ui.mode = Mode::Idle;
                    ui.last = "stopped after a minute of silence".into();
                    ui.show();
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        match ev {
            Event::Listen => {
                ui.listening = !ui.listening;
                ui.last = if ui.listening { "listening for \"yoho\"" } else { "wake word paused" }.into();
                ui.show();
            }
            Event::Hearing(on) => {
                // A paused wake word has its mic closed; nothing to show then.
                if ui.hearing != on && (cur.is_some() || ui.listening) {
                    ui.hearing = on;
                    if on {
                        ui.partial.clear();
                    }
                    ui.show();
                }
            }
            Event::Partial => {
                // Only while dictating: idle talk is not shown, the wake word is short anyway.
                let Some((began, pcm)) = live.lock().unwrap().take() else { continue };
                if cur.as_ref().is_none_or(|d| began < d.since) || ui.mode != Mode::Dictating {
                    continue;
                }
                let t0 = Instant::now();
                let text = stt.transcribe(&pcm).unwrap_or_default();
                if env::var_os("VOICE_DEBUG").is_some() {
                    eprintln!("voice: partial {:.1}s, {:.2}s whisper: {text:?}",
                        pcm.len() as f32 / RATE as f32, t0.elapsed().as_secs_f32());
                }
                // The utterance may have ended while whisper ran; its own result follows.
                if ui.hearing {
                    ui.partial = clean(&text);
                    ui.show();
                }
            }
            Event::Toggle => {
                if cur.take().is_some() {
                    ui.mode = Mode::Idle;
                    ui.show();
                } else {
                    cur = start_dictation(&mut ui);
                }
            }
            Event::Utterance(began, pcm) => {
                let secs = pcm.len() as f32 / RATE as f32;
                let Some(d) = cur.as_mut() else {
                    // Idle: only a short utterance can be the wake word, and
                    // nothing is transcribed while a call has the mic.
                    if !ui.listening || pcm.len() > WAKE_MAX || mic_in_use_elsewhere() {
                        continue;
                    }
                    let t0 = Instant::now();
                    let text = stt.transcribe(&pcm).unwrap_or_default();
                    let woke = is_wake(&text);
                    eprintln!("voice: idle {secs:.1}s, {:.2}s whisper: {text:?}{}", t0.elapsed().as_secs_f32(),
                        if woke { " -> wake" } else { "" });
                    if woke {
                        cur = start_dictation(&mut ui);
                        ui.say("yoho → listening");
                        ui.show();
                    } else if text.split_whitespace().count() <= 4 {
                        // A short phrase may be a wake word it missed: show it,
                        // so a "your hope" is seen. Longer talk is not shown.
                        ui.say(&text);
                        ui.show();
                    }
                    continue;
                };
                if began < d.since {
                    continue; // started before this dictation: the wake word itself, say
                }
                if d.reader.is_some() || d.viewer.is_some() {
                    // Only "stop" while reading -- the rest is the reply itself,
                    // coming back through the mic -- and only paging while viewing.
                    let text = stt.transcribe(&pcm).unwrap_or_default();
                    eprintln!("voice: {secs:.1}s audio while {}: {text:?}",
                        if d.reader.is_some() { "reading" } else { "viewing" });
                    if let Some(c) = d.reader.as_mut() {
                        if STOP.is_match(&normalize(&text)) || is_wake(&text) {
                            stop_speaking(c);
                            d.reader = None;
                            d.since = Instant::now();
                            d.heard_at = Instant::now();
                            ui.mode = Mode::Dictating;
                            ui.say(&format!("{} → stopped reading", clean(&text)));
                            ui.show();
                        }
                    } else if let Some(key) = view_cmd(&text) {
                        tell_viewer(key);
                        ui.say(&format!("{} → {key}", clean(&text)));
                        ui.show();
                    } else {
                        ui.say(&format!("{} → say \"page down\", \"page up\" or \"close\"", clean(&text)));
                        ui.show();
                    }
                    continue;
                }
                ui.last.clear();
                ui.mode = Mode::Busy;
                ui.show();
                ui.partial.clear(); // shown dimmed through the "…", replaced by the result
                let t0 = Instant::now();
                let text = stt.transcribe(&pcm).unwrap_or_else(|e| {
                    eprintln!("voice: whisper: {e}");
                    String::new()
                });
                eprintln!("voice: {secs:.1}s audio, {:.2}s whisper: {text:?}", t0.elapsed().as_secs_f32());
                d.heard_at = Instant::now();
                ui.mode = Mode::Dictating;
                let mut done = false;
                // Sentence by sentence: one breath can hold a command, the
                // prompt and "yoho" ("Switch to slack. Yoho."), and whatever
                // follows the one that ends the dictation is dropped.
                for sentence in sentences(&text) {
                    let mut heard = classify(sentence);
                    if matches!(heard, Heard::Goto(..) | Heard::Next | Heard::Read | Heard::Show) && !d.typed.is_empty() {
                        heard = Heard::Text(sentence.to_string());
                    }
                    if heard != Heard::Nothing {
                        ui.last = text.clone();
                    }
                    match heard {
                        Heard::Nothing => {}
                        Heard::Text(t) => d.type_text(&t),
                        Heard::Scratch => {
                            if let Some(n) = d.typed.pop() {
                                d.erase(n);
                            }
                        }
                        Heard::Clear => {
                            let n = d.total();
                            d.erase(n);
                            d.typed.clear();
                        }
                        Heard::NewLine => {
                            // herdr sends shift+enter as a plain CR, which would submit.
                            // Backslash-Enter is Claude Code's portable line break, and
                            // leaves one character to erase.
                            send_text(&d.target.pane, "\\");
                            send_keys(&d.target.pane, "enter", 1);
                            d.typed.push(1);
                        }
                        Heard::Submit(t) => {
                            if !t.is_empty() {
                                d.type_text(&t);
                            }
                            // "yoho" with nothing dictated is a way out, not an
                            // empty prompt: stop without pressing Enter.
                            if d.typed.is_empty() {
                                ui.last = "cancelled: nothing dictated".into();
                            } else {
                                send_keys(&d.target.pane, "enter", 1);
                            }
                            done = true;
                        }
                        Heard::Goto(_, _) | Heard::Next => {
                            let r = match &heard {
                                Heard::Goto(name, loose) => navigate(&["goto", name], *loose),
                                _ => navigate(&["next"], false),
                            };
                            match r {
                                // Landed on an agent: keep dictating, into it now.
                                Ok(at) if at.starts_with("agent ") => {
                                    thread::sleep(Duration::from_millis(150)); // herdr settling its focus
                                    match focused_pane() {
                                        Some(t) => {
                                            ui.label = t.label.clone();
                                            ui.last = format!("now at {}", t.label);
                                            d.target = t;
                                            d.since = Instant::now();
                                        }
                                        None => done = true,
                                    }
                                }
                                Ok(at) => {
                                    ui.last = format!("now at {}", at.split_once(' ').map_or(at.as_str(), |x| x.1));
                                    done = true;
                                }
                                Err(e) => match heard {
                                    // "Go fix the tests" was a prompt after all.
                                    Heard::Goto(_, true) => d.type_text(sentence),
                                    // Not found or ambiguous: say so and stop, rather
                                    // than go on typing into the pane you meant to
                                    // leave. "yoho" and the name again retries.
                                    _ => {
                                        ui.last = e;
                                        done = true;
                                    }
                                },
                            }
                        }
                        Heard::Read | Heard::Show => {
                            // The reply of the agent being dictated into; dictation
                            // goes on once it has been read or closed, for an answer.
                            match navigate(&["reply", &d.target.pane], true) {
                                Ok(reply) if heard == Heard::Read => {
                                    d.reader = speak(&speakable(&reply));
                                    if d.reader.is_some() {
                                        ui.mode = Mode::Reading;
                                        ui.last = format!("reading the reply of {} -- say \"stop\"", d.target.label);
                                    }
                                }
                                Ok(reply) => {
                                    d.viewer = show(&reply);
                                    if d.viewer.is_some() {
                                        ui.mode = Mode::Viewing;
                                        ui.last = format!("the reply of {} -- \"page down\", \"close\"", d.target.label);
                                    }
                                }
                                Err(e) => ui.last = e,
                            }
                            // Whatever was said after it in the same breath is dropped.
                            break;
                        }
                        Heard::Stop => done = true,
                        Heard::Cancel => {
                            let n = d.total();
                            d.erase(n);
                            done = true;
                        }
                    }
                    if done {
                        break;
                    }
                }
                // What it heard, and what came of it when that was more than
                // typing: "Switch to herdr. → Nothing called "herdr"".
                if ui.last.is_empty() || ui.last == text {
                    ui.say(&text);
                } else {
                    ui.say(&format!("{text} → {}", ui.last));
                }
                if done {
                    cur = None;
                    ui.mode = Mode::Idle;
                }
                ui.show();
            }
        }
    }
}

// --- clients ----------------------------------------------------------------------------

fn send(cmd: &str) -> std::io::Result<()> {
    UnixStream::connect(socket_path())?.write_all(format!("{cmd}\n").as_bytes())
}

// Send cmd to the daemon, starting it first if it is not running.
fn client(cmd: &str) -> Result<(), String> {
    if send(cmd).is_ok() {
        return Ok(());
    }
    // Not running: start it, then wait for the model to load and the socket to appear.
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    let log = fs::File::create(runtime_dir().join("voice.log")).map_err(|e| e.to_string())?;
    Command::new("setsid")
        .arg(exe)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .spawn()
        .map_err(|e| e.to_string())?;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(20) {
        thread::sleep(Duration::from_millis(100));
        if send(cmd).is_ok() {
            return Ok(());
        }
    }
    Err(format!("the daemon did not start, see {}", runtime_dir().join("voice.log").display()))
}

// The bar's text is Pango markup (for the dimmed live transcript), so whatever
// was heard is escaped.
fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn waybar() {
    let running = UnixStream::connect(socket_path()).is_ok();
    let st: serde_json::Value = fs::read(state_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let mut mode = if running { st["mode"].as_str().unwrap_or("idle") } else { "off" };
    if mode == "idle" && st["listening"] == false {
        mode = "paused";
    }
    let label = st["label"].as_str().unwrap_or("");
    let last = st["last"].as_str().unwrap_or("");
    let mut text = match mode {
        "dictating" | "busy" => format!("{MIC} {}", esc(label)),
        "reading" => format!("{SPEAKER} {}", esc(label)),
        "viewing" => format!("{EYE} {}", esc(label)),
        "idle" => MIC.to_string(),
        _ => MIC_OFF.to_string(), // off, paused
    };
    // Live feedback: a dot while speech is coming in, an ellipsis while it is
    // transcribed, then for a few seconds what it made of it.
    if running && st["hearing"] == true {
        text.push_str(" \u{25cf}");
    } else if mode == "busy" {
        text.push_str(" …");
    }
    let partial = st["partial"].as_str().unwrap_or("");
    if running && !partial.is_empty() && (st["hearing"] == true || mode == "busy") {
        // The live transcript, dimmed: whisper revises it as more comes in. It
        // grows at the end, so the end is what is kept.
        let n = partial.chars().count();
        let tail: String = partial.chars().skip(n.saturating_sub(60)).collect();
        let more = if n > 60 { "…" } else { "" };
        text.push_str(&format!("  <span alpha=\"55%\">“{more}{}”</span>", esc(&tail)));
    } else if let Some(said) = st["said"].as_str().filter(|s| !s.is_empty() && running) {
        let short: String = said.chars().take(60).collect();
        let more = if said.chars().count() > 60 { "…" } else { "" };
        text.push_str(&format!("  “{}{more}”", esc(&short)));
    }
    let tip = match mode {
        "off" => "Voice: not running -- $mod+y starts dictation".to_string(),
        "paused" => format!("Voice: wake word paused -- $mod+Shift+y or right-click resumes\n$mod+y dictates into the focused agent\n{last}"),
        "idle" => format!("Voice: say \"yoho\" or $mod+y to dictate into the focused agent\n$mod+Shift+y or right-click pauses listening\n{last}"),
        "reading" => format!("Reading the reply of {label} aloud\nSay \"stop\" to stop; dictation goes on after it\n\nLast: {last}"),
        "viewing" => format!("The reply of {label} is open\nSay \"page down\", \"page up\", \"top\", \"bottom\", \"close\"\n\nLast: {last}"),
        _ => format!(
            "Dictating into {label}\nSay \"yoho\" to submit, \"scratch that\", \"start over\", \"stop dictation\"\nFirst thing said: \"switch to <name>\", \"next\", \"read reply\", \"show reply\"\n\nLast: {last}"
        ),
    };
    println!("{}", serde_json::json!({"text": text, "class": [format!("voice-{mode}")], "tooltip": esc(&tip)}));
}

// One model load for all the files, as in the daemon: the first transcription
// also pays for warming up (on the GPU, compiling its shaders), the rest show
// the speed dictation actually gets.
fn transcribe_files(paths: &[String]) -> Result<(), String> {
    let stt = Stt::load()?;
    for path in paths {
        // Raw 16 kHz mono s16: either a .wav (header skipped) or headerless .raw.
        let mut bytes = fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        if bytes.starts_with(b"RIFF") {
            bytes.drain(..44);
        }
        let pcm: Vec<i16> = bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        let t0 = Instant::now();
        let text = stt.transcribe(&pcm)?;
        println!("{:.2}s  {:?}  {:?}", t0.elapsed().as_secs_f32(), classify(&text), text);
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let r = match args.get(1).map(String::as_str) {
        Some("daemon") => daemon(),
        Some("dictate") | None => client("dictate"),
        Some("listen") => client("listen"),
        Some("start") => client("ping"),
        Some("waybar") => {
            waybar();
            Ok(())
        }
        Some("transcribe") if args.len() >= 3 => transcribe_files(&args[2..]),
        Some("view") if args.len() == 3 => view(&args[2]),
        _ => Err("usage: voice [start|daemon|dictate|listen|waybar|view <file>|transcribe <file.wav>...]".into()),
    };
    if let Err(e) = r {
        eprintln!("voice: {e}");
        notify("Voice", &e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Speaks out loud: cargo test -- --ignored speak
    #[test]
    #[ignore]
    fn speak_and_stop() {
        assert!(piper_voice().is_some(), "piper or its voice is missing");
        let mut c = speak("Piper is reading replies now. This second sentence should be cut off before it ends.").unwrap();
        thread::sleep(Duration::from_millis(2500));
        assert!(matches!(c.try_wait(), Ok(None)), "still speaking");
        let t0 = Instant::now();
        stop_speaking(&mut c);
        thread::sleep(Duration::from_millis(200));
        let left = Command::new("pgrep").args(["-g", &c.id().to_string()]).output().unwrap().stdout;
        assert!(left.is_empty(), "left running: {}", String::from_utf8_lossy(&left));
        assert!(t0.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn replies() {
        assert_eq!(classify("Read reply."), Heard::Read);
        assert_eq!(classify("Read me the last answer."), Heard::Read);
        assert_eq!(classify("Read it out loud."), Heard::Read);
        assert_eq!(classify("Show the reply."), Heard::Show);
        assert_eq!(classify("Read the file and fix it."), Heard::Text("Read the file and fix it.".into()));
        assert_eq!(view_cmd("Page down."), Some("down"));
        assert_eq!(view_cmd("Go to the top."), Some("top"));
        assert_eq!(view_cmd("Close it."), Some("close"));
        assert_eq!(view_cmd("Hmm, interesting."), None);
        assert!(STOP.is_match(&normalize("the PR is merged and Stop!")));
        let md = "## Done\n\n- **Tests:** pass, see [the PR](https://x/1).\n```sh\nmake\n```\n| a | b |\n|---|---|\nMore at https://example.com";
        assert_eq!(speakable(md), "Done.\nTests: pass, see the PR.\n(code)\n(a table)\nMore at a link.");
        let w = wrap("aaa bbb ccc\n# H", 7);
        assert_eq!(w.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["aaa ", "bbb ccc", "# H"]);
    }

    #[test]
    fn meta_commands() {
        assert_eq!(classify("Scratch that."), Heard::Scratch);
        assert_eq!(classify("Delete the last sentence!"), Heard::Scratch);
        assert_eq!(classify("Start over."), Heard::Clear);
        assert_eq!(classify("New line."), Heard::NewLine);
        assert_eq!(classify("Stop dictation."), Heard::Stop);
        assert_eq!(classify("[BLANK_AUDIO]"), Heard::Nothing);
        assert_eq!(classify(" (music) "), Heard::Nothing);
    }

    #[test]
    fn submit_word() {
        assert_eq!(classify("Yoho."), Heard::Submit(String::new()));
        assert_eq!(classify("Yo-ho!"), Heard::Submit(String::new()));
        assert_eq!(classify("Run the tests, yoho."), Heard::Submit("Run the tests".into()));
        assert_eq!(classify("Run the tests. Yo ho."), Heard::Submit("Run the tests".into()));
        assert_eq!(classify("Fix the yoyo bug."), Heard::Text("Fix the yoyo bug.".into()));
        assert_eq!(classify("Your hope."), Heard::Submit(String::new()));
        assert_eq!(classify("Yoohoo."), Heard::Submit(String::new()));
        assert_eq!(classify("Run it. Yo ho. Yo ho!"), Heard::Submit("Run it".into()));
        assert_eq!(
            classify("[ Inaudible ] Yo ho. [ Inaudible ] Yo ho. [ Inaudible ]"),
            Heard::Submit(String::new())
        );
        assert_eq!(classify("Check [CLICKING] the logs."), Heard::Text("Check the logs.".into()));
    }

    #[test]
    fn navigation() {
        assert_eq!(classify("Switch to scribecut sway."), Heard::Goto("scribecut sway".into(), false));
        assert_eq!(classify("Go to the Slack workspace."), Heard::Goto("the slack workspace".into(), false));
        assert_eq!(classify("Sway slack."), Heard::Goto("slack".into(), true));
        assert_eq!(classify("Go fix the tests."), Heard::Goto("fix the tests".into(), true));
        assert_eq!(
            sentences("Sway slack. Yo-ho. Sway slack."),
            vec!["Sway slack.", "Yo-ho.", "Sway slack."]
        );
        assert_eq!(sentences("Run the tests, yoho."), vec!["Run the tests, yoho."]);
        assert_eq!(classify("Next waiting."), Heard::Next);
        assert_eq!(classify("Next."), Heard::Next);
        assert_eq!(classify("Go to the next one."), Heard::Next);
        assert_eq!(classify("Next line."), Heard::NewLine);
        assert_eq!(classify("Next, fix the tests."), Heard::Text("Next, fix the tests.".into()));
    }

    #[test]
    fn wake_word() {
        for w in ["Yoho.", "Yo-ho. Yo-ho.", "Yo ho!", "Hey, yoho.", "Your hope.", "Yo, who?", "Yoohoo.", "Your home.", "[ Inaudible ] Yo ho."] {
            assert!(is_wake(w), "{w}");
        }
        for w in ["This is your hope.", "Yoho, run the tests.", "Yo.", "Hope so.", "Who?"] {
            assert!(!is_wake(w), "{w}");
        }
    }
}
