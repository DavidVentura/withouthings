//! End to end: the relinked image must behave as stock does on the paths no
//! other test reaches, and stock must never write the RAM the relinked library
//! lives in.
//!
//! The console run types the same commands into both images at the same virtual
//! times, with no outside input on wall-clock time, so the two transcripts can
//! be compared byte for byte. It ends in three faults, each followed by the
//! reboot the fault handler asks for, because the fault handler is the code that
//! reads the kernel's own structures by address.
//!
//! The library's RAM is filled with a marker before stock runs anything, and
//! read back at the end. The app writes some fixed RAM addresses only on paths
//! like the crash dump, so a run that never crashes cannot show that the library
//! is safe where the relink put it.

mod common;

use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use common::{client, relink, renode_binary, repository, require, scratch, symbol_address, tail, CoreSlot, Renode, Rig};

const CONSOLE_RUN_TIMEOUT: Duration = Duration::from_secs(600);
const BOOT_TIMEOUT: Duration = Duration::from_secs(60);
const CONSOLE_DONE: &str = "=== console run done ===";
/// Virtual seconds before the console has printed its first prompt.
const BOOTED: &str = "8.0";
/// The line editor's queue takes eight bytes, so a line is typed in parts with
/// room for the editor to drain each.
const KEYS_PER_PART: usize = 8;
const PART_SETTLE: &str = "0.05";
const COMMAND_SETTLE: &str = "1.0";
/// A fault dumps the stacks, resets, and boots back to a prompt.
const REBOOT_SETTLE: &str = "12.0";
const FINAL_SETTLE: &str = "5.0";
const FAULT_BANNER: &str = "Fault handler";
const BOOT_BANNER: &str = "boot reason";
const CANARY_TAG: u32 = 0xca00_0000;

enum Step {
    Type(&'static str),
    /// A command that faults the watch, and the wait for the reboot after it.
    Fault(&'static str),
}

/// Commands the phone never sends, from every console command that reads state
/// without needing hardware the rig lacks. `lock` is left out because it waits
/// for a watchdog reset the rig does not model, and `rand` because the rig's
/// generator is not seeded.
const CONSOLE: &[Step] = &[
    Step::Type("probe"),
    Step::Type("adxl rev"),
    Step::Type("adxl get_values"),
    Step::Type("altimeter coef"),
    Step::Type("altimeter get"),
    Step::Type("altimeter dump"),
    Step::Type("ancs info"),
    Step::Type("alarmclock dump"),
    Step::Type("body_temperature dump"),
    Step::Type("bq25180 list"),
    Step::Type("bq25180 request"),
    Step::Type("bq25180 dump"),
    Step::Type("bq25180 status"),
    Step::Type("bq25180 release"),
    Step::Type("calib_test ctx get all"),
    Step::Type("calib_test calib get"),
    Step::Type("calib_test test_params get"),
    Step::Type("calib_test test 1 1"),
    Step::Type("calib_test calibrate local"),
    Step::Type("calibration get light_sensor"),
    Step::Type("charger get_param"),
    Step::Type("conso_log dump"),
    Step::Type("customization_id get"),
    Step::Type("cycle dump"),
    Step::Type("cycle test 0"),
    Step::Type("dblib dump"),
    Step::Type("debug_mask get"),
    Step::Type("digital_crown get_scale_factor"),
    Step::Type("ecb encrypt 000102030405060708090a0b0c0d0e0f 00112233445566778899aabbccddeeff"),
    Step::Type("factory_mode"),
    Step::Type("factory_state get"),
    Step::Type("feature_tags dump"),
    Step::Type("flash_cache_test get_config"),
    Step::Type("get_battery"),
    Step::Type("get_battery adc"),
    Step::Type("greenteg test"),
    Step::Type("greenteg bin get"),
    Step::Type("greenteg config get"),
    Step::Type("gss map 0"),
    Step::Type("gss map 1"),
    Step::Type("gss map 4"),
    Step::Type("hwa10 bat_charger_status"),
    Step::Type("hwa10 acc_calib get"),
    Step::Type("light_sensor request"),
    Step::Type("light_sensor get_id"),
    Step::Type("light_sensor get"),
    Step::Type("light_sensor release"),
    Step::Type("local_notif dump"),
    Step::Type("locale get"),
    Step::Type("max8617x list_modes"),
    Step::Type("max8617x mode_info GREEN_PPG"),
    Step::Type("max8617x request"),
    Step::Type("max8617x registers"),
    Step::Type("max8617x release"),
    Step::Type("mcu_temp get_cal"),
    Step::Type("mcu_temp measure"),
    Step::Type("mcu_temp get_adc"),
    Step::Type("mcuflash get_size"),
    // The bootloader: the application's own flash differs by construction, in
    // the words that name kernel code.
    Step::Type("mcuflash crc32 0xfc000 4096"),
    Step::Type("mcuflash dump 0xfc000 64"),
    Step::Type("mem read 32 0x10000060"),
    Step::Type("pls list"),
    Step::Type("power list"),
    Step::Type("quartz_calib read"),
    Step::Type("raw_data size_get"),
    Step::Type("raw_data du"),
    Step::Type("reset_ctx dump"),
    Step::Type("rtc get_time"),
    Step::Type("settz get"),
    Step::Type("spiflash readid"),
    Step::Type("spiflash readstatus"),
    Step::Type("spiflash readconfig"),
    Step::Type("spiflash get_size"),
    Step::Type("spiflash dump 0 64"),
    Step::Type("sn19020x6 request"),
    Step::Type("sn19020x6 measure"),
    Step::Type("sn19020x6 release"),
    Step::Type("symptoms test"),
    Step::Type("time get"),
    Step::Type("tmp117 request"),
    Step::Type("tmp117 measure"),
    Step::Type("tmp117 release"),
    Step::Type("tracker_goal get 0"),
    Step::Type("tracker_live data"),
    Step::Type("tracker_user get"),
    Step::Type("update state"),
    Step::Type("update test_choice"),
    Step::Type("vasistas steps"),
    Step::Type("vasistas num 1"),
    Step::Type("vasistas last bkp"),
    Step::Type("vasistas dump 0 0 5"),
    Step::Type("wftl list"),
    Step::Type("wftl print origin"),
    Step::Type("wlog get"),
    Step::Type("wlog test"),
    // A driver used without its bus requested faults on the watch too.
    Step::Fault("digital_crown read_motion"),
    Step::Type("reset_ctx dump"),
    Step::Fault("bq25180 dump"),
    Step::Type("reset_ctx dump"),
    Step::Fault("hard_fault gen"),
    Step::Type("reset_ctx dump"),
];
const FAULTS: usize = 3;

/// The relinked library's statics, which nothing in stock may write.
fn library_ram() -> Range<u64> {
    let elf = repository().join("renode-sim/out/relink/relinked.elf");
    let starts = ["__libbss_start", "__libdata_start"].map(|name| symbol_address(&elf, name));
    let ends = ["__libbss_end", "__libdata_end"].map(|name| symbol_address(&elf, name));
    *starts.iter().min().unwrap()..*ends.iter().max().unwrap()
}

fn canary(window: &Range<u64>) -> Vec<u8> {
    (0..(window.end - window.start) / 4)
        .flat_map(|index| (CANARY_TAG | index as u32).to_le_bytes())
        .collect()
}

/// The addresses in `window` whose word no longer holds the marker.
fn overwritten(dump: &[u8], window: &Range<u64>) -> Vec<u64> {
    let marker = canary(window);
    assert_eq!(dump.len(), marker.len(), "the dump covers the whole window");
    (0..dump.len())
        .step_by(4)
        .filter(|&at| dump[at..at + 4] != marker[at..at + 4])
        .map(|at| window.start + at as u64)
        .collect()
}

/// A monitor line that writes `window` of the running machine's memory to `path`.
fn dump_command(window: &Range<u64>, path: &Path) -> String {
    format!(
        "python \"import System; System.IO.File.WriteAllBytes(r'{}', monitor.Machine.SystemBus.ReadBytes({:#x}, {}, True))\"",
        path.display(),
        window.start,
        window.end - window.start
    )
}

fn typed(line: &str) -> Vec<String> {
    let keys: Vec<u8> = line.bytes().chain([b'\r']).collect();
    let mut commands = Vec::new();
    for part in keys.chunks(KEYS_PER_PART) {
        commands.extend(part.iter().map(|key| format!("sysbus.uart0 WriteChar {key}")));
        commands.push(format!("emulation RunFor \"{PART_SETTLE}\""));
    }
    commands
}

fn console_script(image: Option<&Path>, window: &Range<u64>, canary_file: &Path, dump: &Path) -> String {
    let mut lines = Vec::new();
    if let Some(image) = image {
        lines.push(format!("$image=@{}", image.display()));
    }
    lines.push("include @scripts/machine.resc".to_string());
    lines.push("emulation SetAdvanceImmediately true".to_string());
    lines.push("macro debugCable\n\"\"\"\n    sysbus.gpio0 OnGPIO 8 true\n\"\"\"".to_string());
    lines.push("runMacro $debugCable".to_string());
    lines.push(format!("sysbus LoadBinary @{} {:#x}", canary_file.display(), window.start));
    lines.push(format!("emulation RunFor \"{BOOTED}\""));
    for step in CONSOLE {
        let (line, settle) = match step {
            Step::Type(line) => (line, COMMAND_SETTLE),
            Step::Fault(line) => (line, REBOOT_SETTLE),
        };
        lines.extend(typed(line));
        lines.push(format!("emulation RunFor \"{settle}\""));
    }
    lines.push(format!("emulation RunFor \"{FINAL_SETTLE}\""));
    lines.push(dump_command(window, dump));
    lines.push(format!("echo \"{CONSOLE_DONE}\""));
    lines.push("quit".to_string());
    lines.join("\n") + "\n"
}

struct ConsoleRun {
    transcript: PathBuf,
    library_ram: Vec<u8>,
}

fn console_run(name: &str, rig: &Rig, image: Option<&Path>, window: &Range<u64>, slot: CoreSlot) -> ConsoleRun {
    let directory = scratch(name);
    rig.generate(&directory, "rig");
    let canary_file = directory.join("out/canary.bin");
    fs::write(&canary_file, canary(window)).unwrap();
    let dump = directory.join("out/library-ram.bin");
    fs::write(directory.join("run.resc"), console_script(image, window, &canary_file, &dump)).unwrap();
    Renode::run_to_end(&directory, "include @run.resc", slot, CONSOLE_RUN_TIMEOUT);
    let log = fs::read_to_string(directory.join("log")).unwrap_or_default();
    assert!(log.contains(CONSOLE_DONE), "the {name} console run did not finish:\n{}", tail(&log, 30));
    ConsoleRun { transcript: directory.join("out/uart0.log"), library_ram: fs::read(&dump).expect("the run dumped the library's RAM") }
}

fn console_parity(stock: &Path, relinked: &Path) -> (bool, String) {
    let abi = repository().join("renode-sim/abi");
    let out = repository().join("renode-sim/out");
    let compared = Command::new("python3")
        .arg(abi.join("console_parity.py"))
        .arg("--elf")
        .arg(out.join("relink/relinked.elf"))
        .arg("--image")
        .arg(out.join("flash-relinked.bin"))
        .arg(stock)
        .arg(relinked)
        .output()
        .expect("python3 runs");
    let mut said = String::from_utf8_lossy(&compared.stdout).to_string();
    said.push_str(&String::from_utf8_lossy(&compared.stderr));
    (compared.status.success(), said)
}

#[test]
fn a_word_counts_as_overwritten_only_where_the_marker_is_gone() {
    let window = 0x2003_1000..0x2003_1010;
    let mut dump = canary(&window);
    assert!(overwritten(&dump, &window).is_empty());
    dump[9] ^= 1;
    assert_eq!(overwritten(&dump, &window), vec![0x2003_1008]);
}

#[test]
#[ignore = "needs the Renode rig and ~/ref-build; run with --ignored"]
fn the_relinked_image_answers_the_console_as_stock_does() {
    require(&[
        ("Renode", &renode_binary()),
        ("the flash dump", &repository().join("renode-sim/external_flash.bin")),
    ]);
    relink();
    let window = library_ram();
    let relinked_image = repository().join("renode-sim/out/flash-relinked.bin");
    let (stock, relinked) = std::thread::scope(|scope| {
        let stock = scope.spawn(|| console_run("parity-stock-test", &Rig::stock(), None, &window, CoreSlot(0)));
        let relinked = scope.spawn(|| {
            console_run("parity-relinked-test", &Rig::relinked(), Some(&relinked_image), &window, CoreSlot(1))
        });
        (stock.join().unwrap(), relinked.join().unwrap())
    });

    let transcript = String::from_utf8_lossy(&fs::read(&stock.transcript).unwrap()).into_owned();
    assert_eq!(
        transcript.matches(BOOT_BANNER).count(),
        FAULTS + 1,
        "the faults did not each reboot the watch:\n{}",
        tail(&transcript, 40)
    );
    assert!(transcript.matches(FAULT_BANNER).count() >= FAULTS, "a fault did not reach the handler");

    let (same, said) = console_parity(&stock.transcript, &relinked.transcript);
    assert!(same, "the relinked console differs from stock:\n{said}");
    // Against itself, stock differs wherever its words were rewritten as the
    // library's: without that the dumps carried no library address at all.
    let (same, said) = console_parity(&stock.transcript, &stock.transcript);
    assert!(!same, "no word of the stock transcript names the library:\n{said}");

    let written = overwritten(&stock.library_ram, &window);
    assert!(
        written.is_empty(),
        "stock wrote {} words of the relinked library's RAM, the first at {:#x}",
        written.len(),
        written.first().copied().unwrap_or_default()
    );
    // The same window is where the relinked kernel keeps its state, so the
    // marker read back from stock is the RAM the CPU sees.
    assert!(!overwritten(&relinked.library_ram, &window).is_empty(), "the relinked kernel never wrote its own RAM");
}

/// What stock does over WPP, the paths the phone drives.
const TRAFFIC: &[&[&str]] = &[
    &["--probe-only"],
    &["--sync"],
    &["--ecg", "5"],
    &["--ppg", "5"],
    &["--body-temp"],
    &["--raw-data"],
    &["--workout", "10", "--alarm", "--notify"],
    &["--notification", "parity|stock"],
];

#[test]
#[ignore = "needs the Renode rig and ~/ref-build; run with --ignored"]
fn stock_traffic_never_writes_the_relinked_librarys_ram() {
    require(&[
        ("Renode", &renode_binary()),
        ("the flash dump", &repository().join("renode-sim/external_flash.bin")),
    ]);
    relink();
    let window = library_ram();
    let directory = scratch("library-ram-test");
    Rig::stock().generate(&directory, "rig");
    let canary_file = directory.join("out/canary.bin");
    fs::write(&canary_file, canary(&window)).unwrap();
    // The pipe script starts the machine itself. The marker lands a moment into
    // the boot, which the console run covers from reset.
    let renode = Renode::start(
        &directory,
        &format!(
            "include @scripts/wpp-pipe.resc; pause; sysbus LoadBinary @{} {:#x}; start",
            canary_file.display(),
            window.start
        ),
    );
    renode.wait_for_boots(1, BOOT_TIMEOUT).expect("the watch boots");
    for arguments in TRAFFIC {
        let (ok, output) = client(&directory, arguments);
        assert!(ok, "{arguments:?} failed:\n{}", tail(&output, 30));
    }
    let dump = directory.join("out/library-ram.bin");
    renode.monitor(&dump_command(&window, &dump));
    let written = overwritten(&fs::read(&dump).expect("the monitor dumped the library's RAM"), &window);
    assert!(
        written.is_empty(),
        "stock wrote {} words of the relinked library's RAM, the first at {:#x}",
        written.len(),
        written.first().copied().unwrap_or_default()
    );
}
