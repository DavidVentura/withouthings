//! The Renode rig as a test fixture: a scratch copy of renode-sim, the
//! simulated watch started headless in it, and the monitor and console
//! reached from outside.

#![allow(dead_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

pub const MONITOR_PORT: u16 = 7799;
const SHELL_ECHO_TIMEOUT: Duration = Duration::from_secs(60);
const SHELL_QUEUE_BYTES: usize = 8;
const MONITOR_TIMEOUT: Duration = Duration::from_secs(10);
const MONITOR_PROMPT: &str = "(hwa10)";
/// The prompt's colour reset follows its text and can arrive in a later read, so
/// an answer is only whole once the reset has been read too.
const MONITOR_PROMPT_END: &[u8] = b"(hwa10) \x1b[0m";

/// A monitor connection held open for many commands whose answers nobody reads.
/// Renode takes the lines in order, so the only wait is for the socket to take
/// the bytes.
struct MonitorSession {
    socket: TcpStream,
}

impl MonitorSession {
    fn open() -> MonitorSession {
        let socket = TcpStream::connect(("127.0.0.1", MONITOR_PORT))
            .expect("the Renode monitor accepts a connection");
        socket.set_nodelay(true).unwrap();
        MonitorSession { socket }
    }

    fn send(&mut self, command: &str) {
        self.socket.write_all(format!("{command}\n").as_bytes()).unwrap();
    }
}

/// Renode's monitor and the WPP pipe listen on fixed ports, so one test binary
/// runs one such Renode at a time, whichever tests it holds.
static FIXED_PORTS: Mutex<()> = Mutex::new(());

pub struct Renode {
    child: Child,
    _stdin: Option<ChildStdin>,
    monitor: Mutex<Option<TcpStream>>,
    pub directory: PathBuf,
    // Released only after Drop has killed the child, so the ports are free.
    _ports: MutexGuard<'static, ()>,
}

impl Drop for Renode {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Which pair of physical cores a Renode instance runs on, so that instances
/// running side by side do not share one.
#[derive(Clone, Copy)]
pub struct CoreSlot(pub usize);

const CORES_PER_RENODE: usize = 2;

/// The logical CPUs of the `slot`th pair of physical cores, counted from the
/// last core this process may run on.
fn renode_cpus(slot: CoreSlot) -> String {
    let status = fs::read_to_string("/proc/self/status").expect("/proc/self/status is readable");
    let allowed = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .expect("the kernel reports the CPUs this process may use");
    let mut cores: Vec<String> = Vec::new();
    for range in allowed.trim().split(',') {
        let (first, last) = range.split_once('-').unwrap_or((range, range));
        for cpu in first.parse::<usize>().unwrap()..=last.parse::<usize>().unwrap() {
            let siblings = fs::read_to_string(format!("/sys/devices/system/cpu/cpu{cpu}/topology/core_cpus_list"))
                .expect("the kernel reports each CPU's core")
                .trim()
                .to_string();
            if !cores.contains(&siblings) {
                cores.push(siblings);
            }
        }
    }
    let end = cores.len().checked_sub(slot.0 * CORES_PER_RENODE).expect("not enough cores for every Renode slot");
    let start = end.checked_sub(CORES_PER_RENODE).expect("not enough cores for every Renode slot");
    cores[start..end].join(",")
}

/// Renode's CPU thread and its time source hand control to each other at every
/// sync. A thread the scheduler parks on a core in deep idle makes each handoff
/// wait for that core to wake, which slows everything after for as long as the
/// thread stays there, and a machine reset creates a new CPU thread that lands
/// wherever the scheduler puts it. Two physical cores keep Renode's threads on
/// cores that its own work keeps awake.
fn renode_command(slot: CoreSlot) -> Command {
    let mut command = Command::new("taskset");
    command.arg("-c").arg(renode_cpus(slot)).arg(renode_binary());
    command
}

impl Renode {
    /// Renode headless on `script`, with its monitor on MONITOR_PORT and its
    /// output in `directory`'s log.
    pub fn start(directory: &Path, script: &str) -> Renode {
        let ports = FIXED_PORTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let log = fs::File::create(directory.join("log")).unwrap();
        let mut child = renode_command(CoreSlot(0))
            .current_dir(directory)
            .args(["--disable-xwt", "--port", &MONITOR_PORT.to_string(), "-e"])
            .arg(script)
            // Renode exits when its input closes, so the handle is held for the run.
            .stdin(Stdio::piped())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("Renode starts");
        let stdin = child.stdin.take();
        Renode { child, _stdin: stdin, monitor: Default::default(), directory: directory.to_path_buf(), _ports: ports }
    }

    /// Renode on a script that runs to its own `quit`, with no monitor port, so
    /// several can run at once. Returns once Renode has exited.
    pub fn run_to_end(directory: &Path, script: &str, slot: CoreSlot, timeout: Duration) {
        let log = fs::File::create(directory.join("log")).unwrap();
        let mut child = renode_command(slot)
            .current_dir(directory)
            .args(["--disable-xwt", "--console", "-e"])
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("Renode starts");
        let deadline = Instant::now() + timeout;
        while child.try_wait().expect("Renode is waitable").is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("Renode did not finish {script:?} within {}s", timeout.as_secs());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    pub fn wait_for(&self, needle: &str, timeout: Duration) -> Result<(), String> {
        self.wait_for_count(needle, 1, timeout)
    }

    pub fn wait_for_count(&self, needle: &str, count: usize, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.log().matches(needle).count() >= count {
                return Ok(());
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        Err(format!(
            "the watch did not print {needle:?} {count} times within {}s; the log ends with:\n{}",
            timeout.as_secs(),
            tail(&self.log(), 40)
        ))
    }

    /// One line at the debug console, paced by the echo: the reader's queue
    /// (the xQueueCreate at 0x59f66) holds eight bytes, so a line is written at
    /// most a queue's worth at a time and the next part waits until the line
    /// editor has echoed the last. The terminator is CR, since the editor's
    /// jump table at 0x59dcc ignores LF.
    pub fn shell(&self, line: &str) {
        let mut monitor = MonitorSession::open();
        let typed_from = self.log().len();
        let mut echoed = String::new();
        for part in line.as_bytes().chunks(SHELL_QUEUE_BYTES) {
            for byte in part {
                monitor.send(&format!("sysbus.uart0 WriteChar {byte}"));
            }
            echoed.push_str(std::str::from_utf8(part).unwrap());
            let deadline = Instant::now() + SHELL_ECHO_TIMEOUT;
            while !self.log().get(typed_from..).unwrap_or("").contains(&echoed) {
                assert!(
                    Instant::now() < deadline,
                    "the console never echoed {echoed:?}; the log ends with:\n{}",
                    tail(&self.log(), 20)
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        monitor.send("sysbus.uart0 WriteChar 13");
    }

    pub fn log(&self) -> String {
        String::from_utf8_lossy(&fs::read(self.directory.join("out/uart0.log")).unwrap_or_default())
            .into_owned()
    }

    pub fn wait_for_boots(&self, boots: usize, timeout: Duration) -> Result<(), String> {
        self.wait_for_count("Add WPPS chars.", boots, timeout)
    }

    /// One monitor command, one answer. Renode echoes the command before the
    /// result, and the telnet negotiation bytes at the start of the session are
    /// not text, so both are dropped. The prompt is what says an answer is whole,
    /// and the monitor only offers one at the start of its first session, so the
    /// one session is kept for the whole run.
    pub fn monitor(&self, command: &str) -> String {
        let mut session = self.monitor.lock().unwrap();
        let socket = session.get_or_insert_with(|| {
            let mut socket = TcpStream::connect(("127.0.0.1", MONITOR_PORT))
                .expect("the Renode monitor accepts a connection");
            socket.set_read_timeout(Some(MONITOR_TIMEOUT)).unwrap();
            read_to_prompt(&mut socket, "the banner");
            socket
        });
        socket.write_all(format!("{command}\n").as_bytes()).unwrap();
        answer_after_echo(&String::from_utf8_lossy(&read_to_prompt(socket, command)), command)
    }
}

pub fn holds_whole_prompt(read: &[u8]) -> bool {
    read.windows(MONITOR_PROMPT_END.len()).any(|window| window == MONITOR_PROMPT_END)
}

pub fn answer_after_echo(raw: &str, command: &str) -> String {
    let (_, answer) = raw
        .split_once(command)
        .unwrap_or_else(|| panic!("the monitor did not echo {command:?}: {raw:?}"));
    answer
        .lines()
        .map(|line| strip_colour(line).trim().to_string())
        .filter(|line| !line.is_empty() && !line.starts_with(MONITOR_PROMPT))
        .collect::<Vec<_>>()
        .join(" ")
}

fn read_to_prompt(socket: &mut TcpStream, command: &str) -> Vec<u8> {
    let mut answer = Vec::new();
    let mut chunk = [0u8; 4096];
    while !holds_whole_prompt(&answer) {
        let read = socket
            .read(&mut chunk)
            .unwrap_or_else(|error| panic!("the monitor never finished {command:?}: {error}"));
        assert!(read > 0, "the monitor closed during {command:?}");
        answer.extend_from_slice(&chunk[..read]);
    }
    answer
}

pub fn strip_colour(line: &str) -> String {
    let mut out = String::new();
    let mut characters = line.chars();
    while let Some(c) = characters.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        for skip in characters.by_ref() {
            if skip == 'm' {
                break;
            }
        }
    }
    out
}

pub fn tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

pub fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

pub fn renode_binary() -> PathBuf {
    match std::env::var("RENODE") {
        Ok(path) => PathBuf::from(path),
        Err(_) => PathBuf::from(std::env::var("HOME").unwrap_or_default())
            .join("renode-portable/renode"),
    }
}

/// The address an ELF32-LE symbol table gives a name.
///
/// The relinked library's statics are laid out by the linker, so where
/// xTickCount lands moves whenever the kernel or the port changes size. Reading
/// it out of the ELF is the only form of the address that stays true.
pub fn symbol_address(elf: &Path, want: &str) -> u64 {
    let data = fs::read(elf).expect("the relinked ELF is readable");
    let u32_at = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
    let u16_at = |at: usize| u16::from_le_bytes(data[at..at + 2].try_into().unwrap());
    let headers = u32_at(0x20) as usize;
    let entry = u16_at(0x2E) as usize;
    let count = u16_at(0x30) as usize;
    for index in 0..count {
        let header = headers + index * entry;
        if u32_at(header + 4) != 2 {
            continue; // SHT_SYMTAB
        }
        let table = u32_at(header + 0x10) as usize;
        let size = u32_at(header + 0x14) as usize;
        let strings = u32_at(headers + u32_at(header + 0x18) as usize * entry + 0x10) as usize;
        for at in (table..table + size).step_by(16) {
            let name = strings + u32_at(at) as usize;
            let end = data[name..].iter().position(|&b| b == 0).unwrap() + name;
            if &data[name..end] == want.as_bytes() {
                return u32_at(at + 4) as u64;
            }
        }
    }
    panic!("{} defines no {want}", elf.display());
}

static RELINKED: Once = Once::new();

/// Link the source kernel against the app blob, for the rigs that run the result.
/// Once per test binary: the link rewrites renode-sim/out, which another test
/// may be reading, and the same inputs give the same image.
pub fn relink() {
    RELINKED.call_once(link_source_kernel);
}

fn link_source_kernel() {
    let relink = Command::new(repository().join("renode-sim/abi/relink.sh"))
        .output()
        .expect("abi/relink.sh runs");
    assert!(
        relink.status.success(),
        "abi/relink.sh failed:\n{}",
        String::from_utf8_lossy(&relink.stderr)
    );
    print!("{}", String::from_utf8_lossy(&relink.stdout));
}

pub fn require(prerequisites: &[(&str, &Path)]) {
    for (what, path) in prerequisites {
        assert!(path.exists(), "{what} is not at {}", path.display());
    }
}

/// A scratch copy of the rig: Renode writes its outputs next to the scripts it
/// runs, and the models and images are large, so everything is symlinked and
/// only the scripts are copied.
///
/// Renode resolves every `@path` against the working directory and not against
/// the file that names it, so the copy reproduces renode-sim's directory shape:
/// scripts/ is a real directory of copied scripts and models/ is one symlink.
pub fn scratch(name: &str) -> PathBuf {
    let source = repository().join("renode-sim");
    let directory = repository().join("target").join(name);
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(directory.join("out/frames")).expect("the scratch directory is creatable");
    fs::create_dir_all(directory.join("scripts")).expect("the scratch directory is creatable");
    for entry in fs::read_dir(source.join("scripts")).expect("renode-sim/scripts is readable") {
        let entry = entry.unwrap();
        fs::copy(entry.path(), directory.join("scripts").join(entry.file_name()))
            .expect("the script copies");
    }
    for entry in fs::read_dir(source).expect("renode-sim is readable") {
        let entry = entry.unwrap();
        let name = entry.file_name();
        // A run writes its own `log` here, and a link would send every run's log
        // into the one file in renode-sim.
        if name == "out" || name == "scripts" || name == "log" {
            continue;
        }
        let target = directory.join(&name);
        std::os::unix::fs::symlink(entry.path(), &target).expect("the link is creatable");
    }
    directory
}

pub fn client(directory: &Path, arguments: &[&str]) -> (bool, String) {
    let dump = repository().join("renode-sim/external_flash.bin");
    let mut command = Command::new(env!("CARGO_BIN_EXE_wpp-sim-client"));
    command
        .current_dir(directory)
        .arg("--secret-from-dump")
        .arg(&dump)
        .args(arguments)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = command.spawn().expect("the client starts");
    let finished = child
        .wait_with_output()
        .expect("the client is waitable");
    let mut output = String::from_utf8_lossy(&finished.stdout).to_string();
    output.push_str(&String::from_utf8_lossy(&finished.stderr));
    (finished.status.success(), output)
}

/// Where the symbol table to resolve a rig's addresses against lives. A stock
/// image has no ELF, so its partition table stands in.
#[derive(Clone, Debug, PartialEq)]
pub enum Symbols {
    Partition,
    Elf(PathBuf),
}

impl Symbols {
    fn argument(&self) -> String {
        match self {
            Symbols::Partition => "partition".to_string(),
            Symbols::Elf(path) => path.display().to_string(),
        }
    }
}

/// The image a rig is generated for: the internal-flash binary the addresses
/// are read out of, and the symbols to resolve them against.
pub struct Rig {
    pub image: PathBuf,
    pub symbols: Symbols,
}

impl Rig {
    pub fn stock() -> Rig {
        Rig {
            image: repository().join("renode-sim/flash.bin"),
            symbols: Symbols::Partition,
        }
    }

    pub fn relinked() -> Rig {
        Rig {
            image: repository().join("renode-sim/out/flash-relinked.bin"),
            symbols: Symbols::Elf(repository().join("renode-sim/out/relink/relinked.elf")),
        }
    }

    /// Resolve abi/sim.yaml against this image and write the fragments the run
    /// scripts include, into the scratch rig rather than into the source tree.
    pub fn generate(&self, directory: &Path, into: &str) {
        let repository = repository();
        let generated = Command::new("python3")
            .arg(repository.join("renode-sim/abi/rig.py"))
            .arg("--image")
            .arg(&self.image)
            .args(["--symbols", &self.symbols.argument()])
            .arg("--out")
            .arg(directory.join("out").join(into))
            .output()
            .expect("python3 runs");
        assert!(
            generated.status.success(),
            "abi/rig.py refused the {into} addresses: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        print!("{}", String::from_utf8_lossy(&generated.stdout));
    }
}

