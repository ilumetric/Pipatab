//! Pipatab server: turns a tablet with a stylus into a wireless graphics
//! tablet for Windows by injecting its pen input as a synthetic pen device.

mod hub;
mod injector;
mod monitors;
mod platform;
mod protocol;
mod rtc;
mod server;
mod session;
mod ws;

use std::net::{TcpListener, UdpSocket};
use std::process::ExitCode;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, OnceLock};

use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::core::BOOL;

use hub::Hub;
use injector::Injector;

/// Stamped at build time from the git tag (see build.rs).
const VERSION: &str = env!("PIPATAB_VERSION");

const USAGE: &str = "\
Usage: Pipatab.exe [options]

  -port <n>        HTTP/WebSocket port, also used for the UDP transport (default 1701)
  -bind <addr>     Bind address (default 0.0.0.0)
  -code <code>     Access code required in the URL (?code=...)
  -monitor <id>    Initial monitor device name, e.g. \\\\.\\DISPLAY2 (default: primary)
  -no-udp          Disable the UDP transport; pen data uses the WebSocket only
  -dry-run         Accept connections and measure, but inject nothing
  -selftest        Check that pen injection works on this machine, then exit
  -version         Print the version and exit
";

struct Options {
    port: u16,
    bind: String,
    code: String,
    monitor: Option<String>,
    udp: bool,
    dry_run: bool,
    self_test: bool,
}

enum Parsed {
    Run(Options),
    Exit(ExitCode),
}

fn parse_args(args: impl Iterator<Item = String>) -> Parsed {
    let mut opts =
        Options { port: 1701, bind: "0.0.0.0".into(), code: String::new(), monitor: None, udp: true, dry_run: false, self_test: false };
    let mut args = args.peekable();

    while let Some(arg) = args.next() {
        // Accept -flag, --flag, -flag value and -flag=value.
        let trimmed = arg.trim_start_matches('-');
        if trimmed.len() == arg.len() {
            eprintln!("Unexpected argument: {arg}\n\n{USAGE}");
            return Parsed::Exit(ExitCode::from(2));
        }
        let (name, inline) = match trimmed.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (trimmed, None),
        };
        let value = |args: &mut std::iter::Peekable<_>| inline.clone().or_else(|| args.next());

        match name {
            "port" => match value(&mut args).and_then(|v| v.parse().ok()) {
                Some(p) => opts.port = p,
                None => {
                    eprintln!("-port needs a number between 1 and 65535");
                    return Parsed::Exit(ExitCode::from(2));
                }
            },
            "bind" => opts.bind = value(&mut args).unwrap_or(opts.bind),
            "code" => opts.code = value(&mut args).unwrap_or_default(),
            "monitor" => opts.monitor = value(&mut args).filter(|m| !m.is_empty()),
            "no-udp" => opts.udp = false,
            "dry-run" => opts.dry_run = true,
            "selftest" => opts.self_test = true,
            "version" => {
                println!("Pipatab {VERSION}");
                return Parsed::Exit(ExitCode::SUCCESS);
            }
            "help" | "h" | "?" => {
                print!("{USAGE}");
                return Parsed::Exit(ExitCode::SUCCESS);
            }
            _ => {
                eprintln!("Unknown option: {arg}\n\n{USAGE}");
                return Parsed::Exit(ExitCode::from(2));
            }
        }
    }
    Parsed::Run(opts)
}

/// The outbound IPv4 address, via the UDP-connect trick (no packet is sent).
fn preferred_local_ip() -> Option<String> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then(|| ip.to_string())
}

static HUB: OnceLock<Arc<Hub>> = OnceLock::new();

/// Ctrl+C, console close, logoff: lift the pen before the process goes away,
/// so a held contact is never left stuck in Windows.
unsafe extern "system" fn on_console_event(_kind: u32) -> BOOL {
    log!("Shutting down");
    if let Some(hub) = HUB.get() {
        hub.shutdown();
    }
    std::process::exit(0);
}

fn self_test() -> ExitCode {
    let monitors = monitors::enumerate();
    let sel = monitors::selection(&monitors, &[]);
    match Injector::new(sel.union, sel.rects).and_then(|mut inj| inj.self_test()) {
        Ok(()) => {
            println!("Pen injection OK");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Pen injection FAILED: {e}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let opts = match parse_args(std::env::args().skip(1)) {
        Parsed::Run(opts) => opts,
        Parsed::Exit(code) => return code,
    };

    // A failure in any thread is reported like every other log line; the
    // threads themselves decide whether it is fatal.
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        log!("Internal error in thread '{}': {info}", thread.name().unwrap_or("?"));
    }));

    platform::init_dpi_awareness();
    if opts.self_test {
        return self_test();
    }
    platform::raise_process_priority();

    log!("Pipatab {VERSION}");
    for m in monitors::enumerate() {
        let primary = if m.primary { "  [primary]" } else { "" };
        log!("  {:<14} {}  {}x{} at ({},{}){primary}", m.id, m.name, m.width, m.height, m.left, m.top);
    }
    if opts.dry_run {
        log!("Dry run: pen input is measured but NOT injected");
    }

    let hub = match Hub::start(opts.monitor.clone(), opts.dry_run) {
        Ok(hub) => hub,
        Err(e) => {
            log!("Pen injection unavailable: {e} (Windows 10 1809+ required)");
            return ExitCode::FAILURE;
        }
    };
    let _ = HUB.set(Arc::clone(&hub));
    hub.watch_displays();
    // SAFETY: the handler is a plain function that lives for the whole process.
    unsafe { SetConsoleCtrlHandler(Some(on_console_event), 1) };

    let listener = match TcpListener::bind((opts.bind.as_str(), opts.port)) {
        Ok(listener) => listener,
        Err(e) => {
            log!("Failed to bind {}:{}: {e}", opts.bind, opts.port);
            hub.shutdown();
            return ExitCode::FAILURE;
        }
    };

    let rtc = if opts.udp {
        match rtc::start(Arc::clone(&hub), &opts.bind, opts.port) {
            Ok(handle) => Some(handle),
            Err(e) => {
                log!("UDP transport disabled: {e}");
                None
            }
        }
    } else {
        None
    };

    let suffix = if opts.code.is_empty() { String::new() } else { format!("?code={}", opts.code) };
    log!("------------------------------------------");
    match preferred_local_ip() {
        Some(ip) => log!("  Open on your tablet:  http://{ip}:{}{suffix}", opts.port),
        None => log!("  Listening on port {} (no LAN address detected)", opts.port),
    }
    log!("  Transports: WebSocket{}", if rtc.is_some() { " + UDP" } else { "" });
    log!("------------------------------------------");

    let ctx = Arc::new(server::Context {
        hub,
        rtc,
        version: VERSION,
        access_code: opts.code,
        next_session: AtomicU64::new(1),
    });
    server::serve(listener, ctx);
    ExitCode::SUCCESS
}
