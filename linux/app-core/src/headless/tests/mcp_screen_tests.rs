//! What `mcp-screen` does once the machine that it was started for has ended, or another one has its slot, or its
//! user has turned MCP off.

use super::*;
use crate::headless::mcp_pair::stopped;
use crate::headless::mcp_run::HeldRun;
use crate::headless::mcp_screen::{LinuxScreenBackend, helper};
use crate::machine::load;
use crate::native_screendump::tests::{SMALL_PPM, screen, small_picture};
use crate::process_stat::stand_in::write_stat;
use crate::vm_args::FORWARDED_INPUT_SOCKET;
use crate::vmm_backend::NATIVE_VMM_BINARY;
use crate::vmm_control::VMM_CONTROL_SOCKET;
use crate::vmm_control::stand_in::MockVmmServer;
use guesthouse_basics::json_text::compact;
use guesthouse_frame_socket::FrameListener;
use guesthouse_mcp_core::wire::serve_stdio;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

/// What listens on the sockets here is this process, and so it is the VM.
fn vm() -> u32 {
    std::process::id()
}

/// QEMU's monitor in the first slot, which keeps what it was told and does `meanwhile` as it is told it.
struct Qemu {
    path: PathBuf,
    heard: Arc<Mutex<Vec<Value>>>,
    serves: Option<JoinHandle<()>>,
}

impl Qemu {
    fn start(context: &Context) -> Self {
        Self::doing(context, |_, _| {})
    }

    /// `meanwhile` is given the command and how many of its name came before it.
    fn doing(context: &Context, meanwhile: impl Fn(&str, usize) + Send + 'static) -> Self {
        let path = context.run_folder(None).join("qmp.sock");
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let heard = Arc::new(Mutex::new(Vec::<Value>::new()));
        let kept = heard.clone();
        let serves = thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let _ = stream.write_all(b"{\"QMP\": {}}\n");
                let mut lines = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while lines.read_line(&mut line).is_ok_and(|read| read > 0) {
                    let said: Value = serde_json::from_str(&line).unwrap();
                    line.clear();
                    let name = said["execute"].as_str().unwrap().to_owned();
                    if name == "end" {
                        return;
                    }
                    if name == "screendump" {
                        fs::write(said["arguments"]["filename"].as_str().unwrap(), SMALL_PPM).unwrap();
                    }
                    if name != "qmp_capabilities" {
                        let before = {
                            let mut heard = kept.lock().unwrap();
                            heard.push(said);
                            heard.iter().filter(|other| other["execute"] == name).count() - 1
                        };
                        meanwhile(&name, before);
                    }
                    let _ = stream.write_all(b"{\"return\": {}}\n");
                }
            }
        });
        Self { path, heard, serves: Some(serves) }
    }

    fn heard(&self) -> Vec<Value> {
        self.heard.lock().unwrap().clone()
    }

    /// Each key and button it was told of, `+` for down.
    fn typed(&self) -> Vec<String> {
        let told = |event: &Value| {
            let data = &event["data"];
            let name = data["key"]["data"].as_str().or(data["button"].as_str())?;
            Some(format!("{}{name}", if data["down"] == true { '+' } else { '-' }))
        };
        let heard = self.heard();
        let events = heard.iter().filter_map(|said| said["arguments"]["events"].as_array());
        events.flatten().filter_map(told).collect()
    }
}

impl Drop for Qemu {
    fn drop(&mut self) {
        if let Ok(mut stream) = UnixStream::connect(&self.path) {
            let _ = stream.write_all(b"{\"execute\": \"end\"}\n");
        }
        let _ = self.serves.take().unwrap().join();
    }
}

struct Pc {
    _scratch: Scratch,
    context: Context,
}

impl Pc {
    /// With a machine that MCP may use, which runs, and one that it may not, which doesn't.
    fn new(kind: Kind) -> Self {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        make(&context, "ours", "Ours", kind);
        make(&context, "theirs", "Theirs", kind);
        allow(&context, true);
        context.make_run_folder(None).unwrap();
        running(&context, &load(&context, "ours").unwrap(), vm());
        Self { _scratch: scratch, context }
    }

    fn ours(&self) -> Machine {
        load(&self.context, "ours").unwrap()
    }

    fn socket(&self, name: &str) -> PathBuf {
        self.context.run_folder(None).join(name)
    }
}

fn allow(context: &Context, on: bool) {
    let mut machine = load(context, "ours").unwrap();
    machine.allow_mcp = on;
    machine.save(context).unwrap();
}

/// Turns ours off and starts theirs in its slot. The pid was free again, so only its start time is another.
fn theirs_takes_the_slot(context: &Context) {
    running(context, &load(context, "theirs").unwrap(), vm());
    write_stat(context, vm(), 'S', 777_777);
}

fn ours_starts_again(context: &Context) {
    write_stat(context, vm(), 'S', 888_888);
}

/// Deletes ours and makes another one that gets its id, its disk, its slot and even its process.
fn ours_is_made_anew(context: &Context) {
    fs::remove_dir_all(load(context, "ours").unwrap().folder(context)).unwrap();
    make(context, "ours", "Ours", Kind::Linux);
    allow(context, true);
}

fn ask(helper: &mut LinuxScreenBackend, request: Value) -> Value {
    let mut out = Vec::new();
    serve_stdio(helper, format!("{}\n", compact(&request)).as_bytes(), &mut out).unwrap();
    serde_json::from_slice(&out).unwrap()
}

fn shot() -> Value {
    json!({"op": "screenshot", "format": "png"})
}

fn enter() -> Value {
    json!({"op": "input", "actions": [{"type": "key", "key": "enter"}]})
}

fn text(text: &str) -> Value {
    json!({"op": "input", "actions": [{"type": "text", "text": text}]})
}

fn assert_gone(what: &str, answer: &Value) {
    assert_eq!(answer["code"], "vm_not_running", "{what}: {answer}");
    assert!(answer["message"].as_str().unwrap().contains("Nothing was sent"), "{what}: {answer}");
    assert!(answer.get("data").is_none(), "{what}: {answer}");
}

#[test]
fn a_machine_that_took_the_slot_is_neither_shown_nor_typed_into() {
    let pc = Pc::new(Kind::Linux);
    let ours = pc.ours();
    let first = Qemu::start(&pc.context);
    let mut helper = helper(&pc.context, &ours).unwrap();
    assert_eq!(ask(&mut helper, shot())["ok"], true);
    assert_eq!(ask(&mut helper, enter())["ok"], true);
    assert_eq!(first.typed(), ["+ret", "-ret"]);
    drop(first);

    theirs_takes_the_slot(&pc.context);
    let theirs = Qemu::start(&pc.context);
    let (seen, typed) = (ask(&mut helper, shot()), ask(&mut helper, enter()));
    assert_eq!(theirs.heard(), Vec::<Value>::new(), "{seen} {typed}");
    assert_gone("picture", &seen);
    assert_gone("key", &typed);
}

#[test]
fn a_machine_that_took_the_slot_on_the_native_vmm_is_neither_shown_nor_typed_into() {
    let pc = Pc::new(Kind::Linux);
    let ours = pc.ours();
    let native = |machine: &Machine| {
        let run = pc.context.run_folder(None).display().to_string();
        let words = [&format!("/x/{NATIVE_VMM_BINARY}"), "--run-dir", &run, "--disk", &machine.disk];
        fake_process(&pc.context, vm(), &words, &[], "");
    };
    let picture = || {
        let _ = fs::remove_file(pc.socket("frames.sock"));
        let (bytes, descriptor) = small_picture();
        screen(&pc.context.run_folder(None), bytes, 32, Some(descriptor))
    };
    native(&ours);
    let first = MockVmmServer::start(pc.socket(VMM_CONTROL_SOCKET));
    let mut helper = helper(&pc.context, &ours).unwrap();
    let shown = picture();
    let seen = ask(&mut helper, shot());
    assert_eq!(seen["ok"], true, "{seen}");
    shown.join().unwrap();
    assert_eq!(ask(&mut helper, enter())["ok"], true);
    assert_eq!(first.recorded().iter().filter(|said| said["op"] == "send_input").count(), 1);
    helper_keeps_no_session_that_ended(first);

    native(&load(&pc.context, "theirs").unwrap());
    write_stat(&pc.context, vm(), 'S', 777_777);
    let _ = fs::remove_file(pc.socket(VMM_CONTROL_SOCKET));
    let theirs = MockVmmServer::start(pc.socket(VMM_CONTROL_SOCKET));
    let (seen, typed) = (ask(&mut helper, shot()), ask(&mut helper, enter()));
    let heard = theirs.recorded();
    // A session with it would keep its end waiting.
    std::mem::forget(theirs);
    assert_eq!(heard, Vec::<Value>::new(), "{seen} {typed}");
    assert_gone("picture", &seen);
    assert_gone("key", &typed);
}

type Change = fn(&Context);

const ENDS: [(&str, Change); 4] = [
    ("another machine", theirs_takes_the_slot),
    ("the next run", ours_starts_again),
    ("another machine of its id", ours_is_made_anew),
    ("off", |context| fs::remove_dir_all(context.processes.join(vm().to_string())).unwrap()),
];

#[test]
fn every_request_is_refused_once_the_run_is_over_and_a_new_helper_serves_the_next() {
    let requests = [
        json!({"op": "connect"}),
        shot(),
        enter(),
        json!({"op": "resize", "width": 800, "height": 600}),
        json!({"op": "clipboard", "action": "set", "text": "secret"}),
        json!({"op": "status"}),
    ];
    for (what, end) in ENDS {
        let pc = Pc::new(Kind::Linux);
        let qemu = Qemu::start(&pc.context);
        let mut old = helper(&pc.context, &pc.ours()).unwrap();
        let word = ask(&mut old, json!({"op": "connect"}))["run"].clone();
        assert!(word.is_string());
        end(&pc.context);
        for request in &requests {
            assert_gone(&format!("{what}, {request}"), &ask(&mut old, request.clone()));
        }
        assert_eq!(qemu.heard(), Vec::<Value>::new(), "{what}");
        if what == "the next run" {
            let mut new = helper(&pc.context, &pc.ours()).unwrap();
            assert_ne!(ask(&mut new, json!({"op": "connect"}))["run"], word);
            assert_eq!(ask(&mut new, shot())["ok"], true);
            assert_eq!(ask(&mut new, enter())["ok"], true);
            assert_gone("the old one all the same", &ask(&mut old, enter()));
        }
    }
}

#[test]
fn a_picture_that_was_taken_as_the_machine_changed_is_not_given_out() {
    for (what, end) in ENDS {
        let pc = Pc::new(Kind::Linux);
        let context = pc.context.clone();
        let _qemu = Qemu::doing(&pc.context, move |name, _| {
            if name == "screendump" {
                end(&context);
            }
        });
        assert_gone(what, &ask(&mut helper(&pc.context, &pc.ours()).unwrap(), shot()));
    }
}

#[test]
fn an_input_stops_at_the_step_at_which_the_machine_is_another_one_and_lets_go_of_nothing_there() {
    for (what, end) in ENDS {
        let pc = Pc::new(Kind::Linux);
        let context = pc.context.clone();
        let qemu = Qemu::doing(&pc.context, move |name, before| {
            if name == "input-send-event" && before == 1 {
                end(&context);
            }
        });
        let mut helper = helper(&pc.context, &pc.ours()).unwrap();
        let drag = json!({"op": "input", "actions": [
            {"type": "mouse_down", "x": 1.0, "y": 1.0}, {"type": "text", "text": "abc"},
        ]});
        let answer = ask(&mut helper, drag);
        assert_eq!(answer["code"], "error", "{what}: nobody is to send it again: {answer}");
        assert!(answer["message"].as_str().unwrap().contains("2 steps"), "{what}: {answer}");
        assert_eq!(qemu.typed(), ["+left"], "{what}");
        assert_gone(what, &ask(&mut helper, enter()));
        assert_eq!(qemu.typed(), ["+left"], "{what}");
    }
}

#[test]
fn mcp_turned_off_ends_it_at_once_and_what_was_down_is_let_go_of() {
    let pc = Pc::new(Kind::Linux);
    let context = pc.context.clone();
    let qemu = Qemu::doing(&pc.context, move |name, before| {
        if name == "input-send-event" && before == 2 {
            allow(&context, false);
        }
    });
    let mut screen = helper(&pc.context, &pc.ours()).unwrap();
    let down = json!({"op": "input", "actions": [{"type": "mouse_down", "x": 1.0, "y": 1.0}]});
    assert_eq!(ask(&mut screen, down)["ok"], true);
    let answer = ask(&mut screen, text("abc"));
    assert_eq!(answer["code"], "permission_denied", "{answer}");
    assert!(answer["message"].as_str().unwrap().contains("One step"), "{answer}");
    assert_eq!(qemu.typed(), ["+left", "+a", "-a", "-left"]);
    let told = qemu.heard().len();
    for request in [shot(), enter(), json!({"op": "status"})] {
        assert_eq!(ask(&mut screen, request)["code"], "permission_denied");
    }
    assert_eq!(qemu.heard().len(), told, "nothing more is asked of it");
    assert!(helper(&pc.context, &pc.ours()).is_err());

    // Whoever turns it on again needs no new helper.
    allow(&pc.context, true);
    assert_eq!(ask(&mut screen, shot())["ok"], true);
}

/// A guest that restarts from inside keeps its VM, and so does one whose settings are saved.
#[test]
fn a_restart_of_the_guest_from_inside_goes_on() {
    let pc = Pc::new(Kind::Linux);
    let first = Qemu::start(&pc.context);
    let mut helper = helper(&pc.context, &pc.ours()).unwrap();
    assert_eq!(ask(&mut helper, shot())["ok"], true);
    drop(first);
    let _again = Qemu::start(&pc.context);
    let mut machine = pc.ours();
    machine.name = "Another name".into();
    machine.save(&pc.context).unwrap();
    assert_eq!(ask(&mut helper, shot())["ok"], true);
    assert_eq!(ask(&mut helper, enter())["ok"], true);
}

/// The path is the slot's, and whoever listens there isn't the VM of the run.
#[test]
fn a_monitor_of_another_process_is_told_nothing() {
    let pc = Pc::new(Kind::Linux);
    fs::remove_dir_all(pc.context.processes.join(vm().to_string())).unwrap();
    running(&pc.context, &pc.ours(), 40);
    let qemu = Qemu::start(&pc.context);
    let mut helper = helper(&pc.context, &pc.ours()).unwrap();
    for request in [shot(), enter()] {
        assert_eq!(ask(&mut helper, request)["ok"], false);
    }
    assert_eq!(qemu.heard(), Vec::<Value>::new());
}

/// What the helper has open goes on leading to the VM that it was opened to.
#[test]
fn the_session_s_input_port_of_the_next_run_hears_nothing() {
    let pc = Pc::new(Kind::Linux);
    let path = pc.socket(FORWARDED_INPUT_SOCKET);
    let first = UnixListener::bind(&path).unwrap();
    let mut helper = helper(&pc.context, &pc.ours()).unwrap();
    let (mut session, _) = first.accept().unwrap();
    assert_eq!(ask(&mut helper, enter())["ok"], true);
    let mut said = [0; 14];
    session.read_exact(&mut said).unwrap();
    assert_eq!(&said, b"k 28 1\nk 28 0\n");

    // The first one's connection is left open, and nothing may go down that either.
    fs::remove_file(&path).unwrap();
    let theirs = UnixListener::bind(&path).unwrap();
    theirs_takes_the_slot(&pc.context);
    assert_gone("key", &ask(&mut helper, enter()));
    session.set_nonblocking(true).unwrap();
    theirs.set_nonblocking(true).unwrap();
    assert_eq!(session.read(&mut said).unwrap_err().kind(), ErrorKind::WouldBlock);
    assert_eq!(theirs.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

/// A Windows guest's pictures come by a socket that stays open, and that another program than the VM serves.
#[test]
fn the_frames_of_the_next_run_are_not_shown_and_its_viewer_stays() {
    let pc = Pc::new(Kind::Windows);
    let run = pc.context.run_folder(None);
    let (bytes, descriptor) = small_picture();
    let shown = screen(&run, bytes, 32, Some(descriptor));
    let mut helper = helper(&pc.context, &pc.ours()).unwrap();
    assert_eq!(ask(&mut helper, shot())["frame_number"], 1);
    fs::remove_file(pc.socket("frames.sock")).unwrap();
    let theirs = FrameListener::bind(&pc.socket("frames.sock")).unwrap();
    theirs.set_nonblocking(true).unwrap();
    theirs_takes_the_slot(&pc.context);
    // The newest picture of ours is still in hand, and is not the screen of anything now.
    assert_gone("picture", &ask(&mut helper, shot()));
    assert_eq!(theirs.accept().err().unwrap().kind(), ErrorKind::WouldBlock);
    drop(helper);
    shown.join().unwrap();
}

#[test]
fn a_pairing_ends_with_the_run_or_with_what_allowed_it() {
    for (what, end) in ENDS {
        let pc = Pc::new(Kind::Windows);
        let ours = pc.ours();
        crate::remote_view::set_allowed(&pc.context, &ours, true).unwrap();
        let run = HeldRun::of(&pc.context, &ours).unwrap();
        assert_eq!(stopped(&run), None);
        end(&pc.context);
        assert!(stopped(&run).unwrap().contains("turned off"), "{what}");
    }
    let pc = Pc::new(Kind::Windows);
    let ours = pc.ours();
    crate::remote_view::set_allowed(&pc.context, &ours, true).unwrap();
    let run = HeldRun::of(&pc.context, &ours).unwrap();
    allow(&pc.context, false);
    assert!(stopped(&run).unwrap().contains("MCP control is off"));
    allow(&pc.context, true);
    assert_eq!(stopped(&run), None);
    crate::remote_view::set_allowed(&pc.context, &ours, false).unwrap();
    assert!(stopped(&run).unwrap().contains("Remote view"));
}

/// Ends the VMM as its process does: its connections close with it.
fn helper_keeps_no_session_that_ended(vmm: MockVmmServer) {
    vmm.drop_replies.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
    std::mem::forget(vmm);
}
