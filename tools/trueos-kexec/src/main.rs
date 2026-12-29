mod boot;
mod elf;
mod kexec;
mod paging;
mod plan;
mod platform;

use std::{
    env, fs,
    fs::OpenOptions,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::Command,
};

use plan::{ModuleInput, Plan};

const INTERNAL_CONFIRMED: &str = "--assume-confirmed";
const DEFAULT_CMDLINE: &str = "timezone=Europe/Berlin keyboard=de";

const USAGE: &str = "\
trueos-kexec - manual Ubuntu-to-TRUEOS kexec handoff

USAGE:
  trueos-kexec inspect [IMAGE]
  trueos-kexec enter [--dry-run] [--cmdline TEXT] [--firmware PATH] [IMAGE]
  trueos-kexec unload

With a single image argument, the `enter` action is implied.
The default image is $TRUEOS_KEXEC_IMAGE, /boot/TRUEOS.elf, or a repository build.

`enter` prompts once, asks sudo for root if needed, loads the image with
kexec_load, and then issues the kexec reboot. It never installs a boot entry,
service, hook, or automatic startup action. `inspect` and `enter --dry-run`
never call kexec or reboot.
";

enum Action {
    Inspect {
        image: PathBuf,
    },
    Enter {
        image: PathBuf,
        dry_run: bool,
        cmdline: String,
        firmware: Option<PathBuf>,
        assume_confirmed: bool,
    },
    Unload,
    Help,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("trueos-kexec: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let action = parse_args(env::args().skip(1).collect())?;
    match action {
        Action::Help => {
            print!("{USAGE}");
            Ok(())
        }
        Action::Inspect { image } => inspect(&image),
        Action::Unload => unload(),
        Action::Enter {
            image,
            dry_run,
            cmdline,
            firmware,
            assume_confirmed,
        } => enter(
            &image,
            dry_run,
            &cmdline,
            firmware.as_deref(),
            assume_confirmed,
        ),
    }
}

fn parse_args(args: Vec<String>) -> Result<Action, String> {
    if args.is_empty() {
        return Ok(Action::Enter {
            image: default_image()?,
            dry_run: false,
            cmdline: DEFAULT_CMDLINE.to_string(),
            firmware: None,
            assume_confirmed: false,
        });
    }
    if matches!(args[0].as_str(), "-h" | "--help" | "help") {
        return Ok(Action::Help);
    }
    if args[0] == "inspect" {
        if args.len() > 2 || args.get(1).is_some_and(|arg| arg.starts_with('-')) {
            return Err("usage: trueos-kexec inspect [IMAGE]".to_string());
        }
        return Ok(Action::Inspect {
            image: match args.get(1) {
                Some(path) => PathBuf::from(path),
                None => default_image()?,
            },
        });
    }
    if args[0] == "unload" {
        if args.len() != 1 {
            return Err("usage: trueos-kexec unload".to_string());
        }
        return Ok(Action::Unload);
    }

    let mut words = args;
    if words.first().is_some_and(|word| word == "enter") {
        words.remove(0);
    }
    let mut dry_run = false;
    let mut assume_confirmed = false;
    let mut cmdline = DEFAULT_CMDLINE.to_string();
    let mut firmware = None;
    let mut image = None;
    let mut index = 0;
    while index < words.len() {
        match words[index].as_str() {
            "--dry-run" => dry_run = true,
            INTERNAL_CONFIRMED => assume_confirmed = true,
            "--cmdline" => {
                index += 1;
                cmdline = words
                    .get(index)
                    .ok_or_else(|| "--cmdline requires a value".to_string())?
                    .clone();
            }
            "--firmware" => {
                index += 1;
                firmware = Some(PathBuf::from(
                    words
                        .get(index)
                        .ok_or_else(|| "--firmware requires a path".to_string())?,
                ));
            }
            value if value.starts_with('-') => {
                return Err(format!("unknown option {value:?}\n\n{USAGE}"));
            }
            value => {
                if image.is_some() {
                    return Err(format!("unexpected extra image path {value:?}"));
                }
                image = Some(PathBuf::from(value));
            }
        }
        index += 1;
    }
    Ok(Action::Enter {
        image: match image {
            Some(image) => image,
            None => default_image()?,
        },
        dry_run,
        cmdline,
        firmware,
        assume_confirmed,
    })
}

fn default_image() -> Result<PathBuf, String> {
    if let Some(path) = env::var_os("TRUEOS_KEXEC_IMAGE") {
        return Ok(PathBuf::from(path));
    }
    let candidates = [
        PathBuf::from("/boot/TRUEOS.elf"),
        PathBuf::from("tgt/usb-release/TRUEOS.elf"),
        PathBuf::from("tgt/pxe-current/TRUEOS.elf"),
    ];
    for candidate in candidates {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err("no TRUEOS image was specified or found by default".to_string())
}

fn inspect(path: &Path) -> Result<(), String> {
    let bytes = read_image(path)?;
    let image = elf::parse(&bytes)?;
    println!("image: {}", path.display());
    println!("format: static x86-64 ELF, TRUEOS loader subset");
    println!("entry: {:#018x}", image.entry);
    println!(
        "virtual span: {:#018x}..{:#018x}",
        image.base,
        image.base + image.size as u64
    );
    println!("load segments: {}", image.segments.len());
    println!("packed image: {} bytes", image.size.div_ceil(4096) * 4096);
    println!(
        "request section: {:#018x}, {} bytes",
        image.requests, image.requests_size
    );
    Ok(())
}

fn enter(
    image_path: &Path,
    dry_run: bool,
    cmdline: &str,
    firmware: Option<&Path>,
    assume_confirmed: bool,
) -> Result<(), String> {
    let image_path = &fs::canonicalize(image_path)
        .map_err(|error| format!("resolve TRUEOS image {}: {error}", image_path.display()))?;
    let firmware_path = firmware
        .map(fs::canonicalize)
        .transpose()
        .map_err(|error| format!("resolve firmware module: {error}"))?;
    let firmware = firmware_path.as_deref();
    let image_bytes = read_image(image_path)?;
    let parsed = elf::parse(&image_bytes)?;

    if kexec::effective_uid() != 0 {
        if dry_run {
            return Err("enter --dry-run needs root to read the UEFI system-table pointers; run it through sudo (it still does not load or boot anything)".to_string());
        }
        if assume_confirmed {
            return Err(
                "the internal confirmation marker is only valid after sudo elevation".to_string(),
            );
        }
        print!(
            "This discards the running Ubuntu kernel and enters TRUEOS without an in-memory return path.\nImage: {}\nEntry: {:#018x}\nA normal reboot or power cycle will still boot Ubuntu again.\nType yes to confirm: ",
            image_path.display(),
            parsed.entry
        );
        if !read_confirmation()? {
            println!("Cancelled.");
            return Ok(());
        }
        let executable =
            env::current_exe().map_err(|error| format!("resolve current executable: {error}"))?;
        let mut command = Command::new("sudo");
        command
            .arg("--")
            .arg(executable)
            .arg("enter")
            .arg(INTERNAL_CONFIRMED);
        if dry_run {
            command.arg("--dry-run");
        }
        command.arg("--cmdline").arg(cmdline);
        if let Some(firmware) = firmware {
            command.arg("--firmware").arg(firmware);
        }
        command.arg(image_path);
        let status = command
            .status()
            .map_err(|error| format!("run sudo: {error}"))?;
        if !status.success() {
            return Err(format!("sudo handoff exited with {status}"));
        }
        return Ok(());
    }

    let host = platform::read_platform()?;
    let modules = match firmware {
        Some(path) => {
            let bytes = fs::read(path)
                .map_err(|error| format!("read firmware module {}: {error}", path.display()))?;
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| "firmware path has no UTF-8 file name".to_string())?;
            vec![ModuleInput {
                path: format!("/EFI/BOOT/{name}"),
                cmdline: "trueos.fw.guc".to_string(),
                bytes,
            }]
        }
        None => Vec::new(),
    };
    let plan = plan::build(&image_bytes, &host, cmdline, modules)?;
    print_plan(&plan, image_path);

    if dry_run {
        println!("dry run complete: no segments were loaded and no reboot was requested");
        return Ok(());
    }
    if !assume_confirmed {
        print!(
            "\nThis will overwrite the running Ubuntu kernel with the plan above.\nType yes to load it and jump without returning to Ubuntu: "
        );
        if !read_confirmation()? {
            println!("Cancelled; nothing was loaded.");
            return Ok(());
        }
    }

    let mut images = vec![
        kexec::Image {
            bytes: &plan.kernel_bytes,
            memory_size: plan.kernel_memory_size as usize,
            physical: plan.kernel_physical,
        },
        kexec::Image {
            bytes: &plan.environment,
            memory_size: plan.environment.len(),
            physical: plan.environment_physical,
        },
        kexec::Image {
            bytes: &plan.executable_file,
            memory_size: plan.executable_file_memory_size as usize,
            physical: plan.executable_file_physical,
        },
    ];
    for module in &plan.modules {
        images.push(kexec::Image {
            bytes: &module.bytes,
            memory_size: module.memory_size as usize,
            physical: module.physical,
        });
    }
    kexec::load(plan.shim_physical, &images)
        .map_err(|error| format!("kexec_load failed: {}", kexec::explain(&error)))?;
    println!("kexec image loaded; committing the jump now");
    if let Err(error) = kexec::jump() {
        let cleanup = kexec::unload()
            .err()
            .map(|error| format!("; unload also failed: {error}"))
            .unwrap_or_else(|| "; the loaded image was removed".to_string());
        return Err(format!(
            "kexec reboot failed: {}{cleanup}",
            kexec::explain(&error)
        ));
    }
    Err("kexec reboot unexpectedly returned".to_string())
}

fn print_plan(plan: &Plan, image_path: &Path) {
    println!("source: {}", image_path.display());
    println!(
        "kernel: virtual {:#018x}, entry {:#018x}, physical {:#x}, {} bytes",
        plan.kernel_virtual,
        plan.kernel_entry_virtual,
        plan.kernel_physical,
        plan.kernel_memory_size
    );
    println!(
        "handoff environment: physical {:#x}, {} bytes",
        plan.environment_physical,
        plan.environment.len()
    );
    println!("page-table root: {:#x}", plan.page_table_root);
    println!("physical entry shim: {:#x}", plan.shim_physical);
    println!(
        "request responses: {} answered, {} unanswered",
        plan.answered_requests, plan.unanswered_requests
    );
    println!("memory map entries: {}", plan.memory_map_entries);
    println!("optional modules: {}", plan.modules.len());
    println!(
        "total kexec payload: {} MiB",
        plan.total_load_bytes().div_ceil(1024 * 1024)
    );
    match plan.framebuffer {
        Some(framebuffer) => println!(
            "framebuffer: {}x{}x{}, physical {:#x}",
            framebuffer.width, framebuffer.height, framebuffer.bpp, framebuffer.physical
        ),
        None => println!("framebuffer: unavailable; TRUEOS must bring up display hardware itself"),
    }
}

fn unload() -> Result<(), String> {
    if kexec::effective_uid() != 0 {
        return Err("unload needs root; run it through sudo".to_string());
    }
    kexec::unload().map_err(|error| format!("kexec unload failed: {}", kexec::explain(&error)))?;
    println!("any staged kexec image was unloaded");
    Ok(())
}

fn read_image(path: &Path) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|error| format!("read TRUEOS image {}: {error}", path.display()))
}

fn read_confirmation() -> Result<bool, String> {
    let _ = io::stdout().flush();
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|error| format!("open /dev/tty for confirmation: {error}"))?;
    let mut tty = BufReader::new(tty);
    let mut line = String::new();
    tty.read_line(&mut line)
        .map_err(|error| format!("read confirmation: {error}"))?;
    Ok(matches!(line.trim(), "yes" | "YES" | "Yes"))
}
