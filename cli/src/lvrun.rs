//! Running VMs that are libvirt domains: `conduit up/view/down/status` drive
//! libvirt, and the helpers systemd starts around the domain (`_backend`,
//! `_virtiofsd`, `_stopped`) live here.
//!
//! The backend's display mode is chosen when it starts: `conduit up --display`
//! / `conduit view` leave the wanted mode in the runtime folder
//! (`libvirt-next-mode`, "none" = headless) right before starting the domain;
//! a start from virt-manager or virsh uses the monitor's mode. The backend
//! records what it got in `libvirt-mode`, which `conduit view` reads to size a
//! window for a VM that is already running.

use crate::boot;
use crate::config;
use crate::hypr;
use crate::mode::{self, Mode};
use crate::net;
use crate::paths::{self, Tool};
use crate::run::{self, Rt, State};
use crate::sys;
use crate::ui::{self, oops};
use crate::units::{self, Scope};
use crate::virt::{self, Kind, Link};
use crate::vm::VmConfig;
use anyhow::{Context, Result};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const NEXT_MODE: &str = "libvirt-next-mode";
const MODE: &str = "libvirt-mode";
/// Present when the next backend start serves Venus (`--venus`).
const NEXT_VENUS: &str = "libvirt-next-venus";
/// How long an ACPI shutdown may take before the VM is forced off.
const SHUTDOWN_GRACE: Duration = run::SHUTDOWN_GRACE;

/// Conduit's VMs: its own, and libvirt VMs `conduit attach` added the GPU to.
pub fn all_names() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(paths::vms_dir())
        .map(|rd| {
            rd.flatten()
                .filter(|e| {
                    e.path().join("vm.json").is_file() || e.path().join("libvirt.json").is_file()
                })
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// Stamp file whose mtime says when a VM was last opened or started.
const LAST_USED: &str = "last-used";

/// Note that `name` was just used (`conduit view`/`up`), for the no-name default.
pub fn mark_used(name: &str) {
    if crate::vm::check_name(name).is_err() || !paths::vm_dir(name).is_dir() {
        return;
    }
    let _ = std::fs::write(paths::vm_dir(name).join(LAST_USED), crate::vm::now() + "\n");
}

/// When a VM was last used: its stamp, else when its config last changed.
fn last_used(name: &str) -> Option<std::time::SystemTime> {
    let d = paths::vm_dir(name);
    [LAST_USED, "vm.json", "libvirt.json"]
        .iter()
        .find_map(|f| std::fs::metadata(d.join(f)).and_then(|m| m.modified()).ok())
}

/// Which VM a command without a NAME means.
#[derive(Debug, PartialEq, Eq)]
pub enum DefaultVm {
    None,
    Only(String),
    /// The most recently used of several; the rest are listed in the hint.
    Recent(String, Vec<String>),
}

/// The pick from (name, last used) pairs: the only one, or the newest
/// (ties and unknown times go to the first name in sorted order).
pub fn pick_default(mut vms: Vec<(String, Option<std::time::SystemTime>)>) -> DefaultVm {
    vms.sort_by(|a, b| a.0.cmp(&b.0));
    match vms.len() {
        0 => DefaultVm::None,
        1 => DefaultVm::Only(vms.remove(0).0),
        _ => {
            let mut best = 0;
            for (i, v) in vms.iter().enumerate() {
                if v.1 > vms[best].1 {
                    best = i;
                }
            }
            let pick = vms.remove(best).0;
            DefaultVm::Recent(pick, vms.into_iter().map(|v| v.0).collect())
        }
    }
}

/// The VM `conduit view` without a NAME opens, saying which when there is a choice.
/// The VM [`default_vm`] would pick, without saying so (the dashboard).
pub fn recent_vm() -> Option<String> {
    let vms = all_names()
        .into_iter()
        .map(|n| {
            let t = last_used(&n);
            (n, t)
        })
        .collect();
    match pick_default(vms) {
        DefaultVm::None => None,
        DefaultVm::Only(n) | DefaultVm::Recent(n, _) => Some(n),
    }
}

pub fn default_vm() -> Result<String> {
    let vms = all_names()
        .into_iter()
        .map(|n| {
            let t = last_used(&n);
            (n, t)
        })
        .collect();
    match pick_default(vms) {
        DefaultVm::None => Err(oops("no VMs yet", "Create one with `conduit create myvm`")),
        DefaultVm::Only(n) => Ok(n),
        DefaultVm::Recent(n, others) => {
            eprintln!(
                "Opening {n}, the most recently used VM (others: {}). \
                 Pick another with `conduit view NAME`.",
                others.join(", ")
            );
            Ok(n)
        }
    }
}

pub fn logs_dir(name: &str) -> PathBuf {
    paths::vm_dir(name).join("logs")
}

fn up_state(link: &Link) -> Option<String> {
    link.virsh().state(&link.domain)
}

fn is_up(link: &Link) -> bool {
    up_state(link).is_some_and(|s| virt::state_is_up(&s))
}

/// Checks and host-side preparation before the domain starts.
fn before_start(name: &str, link: &Link) -> Result<()> {
    crate::sleep::ensure_hook();
    let scope = link.scope()?;
    if !units::ensure_listening(&scope, name) {
        return Err(oops(
            format!("{name}'s GPU backend socket is not listening"),
            format!(
                "Repair it with `conduit {} {name}`",
                if link.kind == Kind::Managed {
                    "libvirt enable"
                } else {
                    "attach"
                }
            ),
        ));
    }
    Tool::Backend.require()?;
    if run::venus() {
        run::need_venus()?;
    }
    if link.kind == Kind::Managed {
        let c = VmConfig::load(name)?;
        run::check_memory(&c)?;
        // Boot the newest kernel installed in the VM (the domain points at
        // these copies).
        if c.kernel.is_none() {
            boot::resolve(&c)?;
        }
        // Normally conduit-net-NAME.service keeps it up; fix it if not.
        net::up(&c)?;
    }
    Ok(())
}

fn write_next_mode(rt: &Rt, mode: Option<Mode>) -> Result<()> {
    let v = mode.map(|m| m.to_string()).unwrap_or_else(|| "none".into());
    std::fs::write(rt.p(NEXT_MODE), v + "\n")?;
    if run::venus() {
        std::fs::write(rt.p(NEXT_VENUS), "1\n")?;
    } else {
        let _ = std::fs::remove_file(rt.p(NEXT_VENUS));
    }
    Ok(())
}

/// The running backend's mode: Some(Some(m)) display, Some(None) headless.
pub(crate) fn running_mode(rt: &Rt) -> Option<Option<Mode>> {
    let s = std::fs::read_to_string(rt.p(MODE)).ok()?;
    let s = s.trim();
    if s == "none" {
        Some(None)
    } else {
        s.parse().ok().map(Some)
    }
}

pub fn up(name: &str, link: &Link, display: Option<Mode>, headless: bool) -> Result<()> {
    link.virsh().reachable()?;
    if up_state(link).as_deref() == Some("paused") {
        link.virsh().run(&["resume", &link.domain])?;
        ui::info(format!("{name} was paused; resumed it"));
        return Ok(());
    }
    if is_up(link) {
        ui::info(format!(
            "{name} is already running (`conduit status {name}`)"
        ));
        return Ok(());
    }
    before_start(name, link)?;
    let rt = Rt::new(name)?;
    let mode = if headless {
        None
    } else {
        Some(display.unwrap_or_else(|| mode::detect().0))
    };
    write_next_mode(&rt, mode)?;
    virt::start(name, link)?;
    ui::info(format!(
        "{name} is starting (libvirt {}){}.",
        link.uri,
        mode.map(|m| format!(" with a {m} display"))
            .unwrap_or_default()
    ));
    if mode.is_some() {
        ui::info(format!("open its screen with `conduit view {name}`"));
    }
    if let Ok(c) = VmConfig::load(name) {
        ui::info(format!(
            "in about 20 seconds: `conduit ssh {name}` (VM address {})",
            c.net().guest_ip
        ));
    }
    Ok(())
}

pub fn view(
    name: &str,
    link: &Link,
    req: Option<Mode>,
    tune_hyprland: bool,
    fullscreen: bool,
    keep_running: bool,
) -> Result<()> {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_none() {
        return Err(oops(
            "no desktop session found (neither WAYLAND_DISPLAY nor DISPLAY is set)",
            "Run `conduit view` from a terminal inside your desktop (Wayland or X11), not over ssh or a text console",
        ));
    }
    let viewer = Tool::Viewer.require()?;
    link.virsh().reachable()?;
    let rt = Rt::new(name)?;
    let logs = logs_dir(name);
    std::fs::create_dir_all(&logs)?;
    let _lock = sys::lock_vm(&rt.p("lock"), name, run::LOCK_WAIT)?;
    // A VM on its way down (closed window, virt-manager Shut Down): let it
    // finish, visibly and with a limit, then start it fresh.
    if up_state(link).as_deref() == Some("in shutdown") {
        ui::info(format!(
            "{name} is shutting down; waiting for it (up to {} s)…",
            SHUTDOWN_GRACE.as_secs()
        ));
        if !sys::wait_for(SHUTDOWN_GRACE, || !is_up(link)) {
            ui::warn(format!(
                "{name} did not finish shutting down; forcing it off"
            ));
            link.virsh().run(&["destroy", &link.domain])?;
        }
        after_stop(name, link);
    }
    let running = is_up(link);
    let mode = if running {
        if up_state(link).as_deref() == Some("paused") {
            ui::info(format!(
                "{name} is paused; the window shows its last frame until `virsh resume {}`",
                link.domain
            ));
        }
        // The backend starts a moment after QEMU: give it time to say its mode.
        sys::wait_for(Duration::from_secs(10), || running_mode(&rt).is_some());
        match running_mode(&rt) {
            Some(Some(m)) => {
                if let Some(r) = req.filter(|r| *r != m) {
                    ui::warn(format!(
                        "{name} is already running at {m}; showing that instead of {r} (`conduit down {name}` first to change it)"
                    ));
                }
                m
            }
            Some(None) => {
                return Err(oops(
                    format!("{name} was started without a display (`up --headless`)"),
                    format!("Run `conduit down {name}`, then `conduit view {name}`"),
                ))
            }
            None => {
                return Err(oops(
                    format!("{name} is running but its GPU backend has not started"),
                    format!("See `conduit logs {name} backend` and `conduit doctor {name}`"),
                ))
            }
        }
    } else {
        let m = match req {
            Some(m) => m,
            None => {
                let (m, src) = mode::detect();
                ui::info(format!("VM display: {m} (from {src})"));
                m
            }
        };
        before_start(name, link)?;
        write_next_mode(&rt, Some(m))?;
        m
    };
    // Before the error path below, which closes the VM's window.
    if running {
        run::check_no_viewer(name, &rt)?;
    }
    let close_stops_vm = !running && !keep_running && config::close_stops_vm();
    let tune = if tune_hyprland {
        match hypr::instance() {
            Some(sig) => {
                let _ = std::fs::remove_file(rt.hypr_state());
                Some(sig)
            }
            None => {
                ui::warn("--tune-hyprland: no running Hyprland found, ignoring it");
                None
            }
        }
    } else {
        None
    };
    let result = (|| -> Result<()> {
        if !running {
            virt::start(name, link)?;
        }
        let whole_run = run::start_viewer(
            name,
            &logs,
            &rt,
            &viewer,
            mode,
            tune.as_deref(),
            fullscreen,
            close_stops_vm,
        )?;
        if whole_run {
            hypr::hook("on", &rt.hypr_state())?;
        }
        let st = State {
            mode: Some(mode.to_string()),
            viewer_comm: paths::comm_of(&viewer),
            watcher_comm: run::self_comm(),
            close_stops_vm,
            ..Default::default()
        };
        rt.save_state(&st)?;
        run::start_watcher(name, &logs, &rt)
    })();
    if let Err(e) = result {
        stop_viewer(&rt);
        if !running {
            let _ = virt::shutdown(link, Duration::from_secs(5));
        }
        return Err(e);
    }
    ui::info(format!(
        "{name} is {}. Ctrl+Alt+F fullscreen, Ctrl+Alt+G capture mouse. {}",
        if running {
            "running; viewer opened"
        } else {
            "starting"
        },
        run::close_note(close_stops_vm, name)
    ));
    Ok(())
}

pub(crate) fn stop_viewer(rt: &Rt) {
    let st = rt.state();
    let me = std::process::id() as i32;
    if let Some(w) = rt.pid("watcher", &st.watcher_comm) {
        if w != me {
            sys::stop_pid(
                &rt.p("watcher.pid"),
                &st.watcher_comm,
                "watcher",
                Duration::from_secs(2),
            );
        }
    }
    if !st.viewer_comm.is_empty() {
        sys::stop_pid(
            &rt.p("viewer.pid"),
            &st.viewer_comm,
            "viewer",
            Duration::from_secs(5),
        );
    }
    for f in ["viewer.pid", "watcher.pid", "state.json"] {
        let _ = std::fs::remove_file(rt.p(f));
    }
    if rt.hypr_state().exists() {
        let _ = hypr::hook("restore", &rt.hypr_state());
    }
    let _ = sys::clear_stale_socket(&rt.display_sock());
}

/// Background: the viewer closed or the domain stopped.
pub fn watch(name: &str, link: &Link) -> Result<()> {
    let rt = Rt::new(name)?;
    let st = rt.state();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let viewer = rt.pid("viewer", &st.viewer_comm).is_some();
        if !is_up(link) {
            ui::info(format!("{name} stopped; closing its window"));
            break;
        }
        if !viewer {
            if st.close_stops_vm && sys::socket_live(&rt.stream_sock()) {
                ui::info(format!(
                    "viewer window closed; {name} keeps running (it is being streamed)"
                ));
            } else if st.close_stops_vm {
                ui::info(format!("viewer window closed; shutting {name} down"));
                // Held while stopping: a new `conduit view` waits for it
                // (and says so) instead of attaching to a VM about to go.
                let _lock = sys::lock_vm(&rt.p("lock"), name, run::LOCK_WAIT)?;
                if !virt::shutdown(link, SHUTDOWN_GRACE)? {
                    ui::warn(format!(
                        "{name} did not power off within {} s; it was forced off",
                        SHUTDOWN_GRACE.as_secs()
                    ));
                }
            } else {
                ui::info(format!("viewer window closed; {name} keeps running"));
            }
            break;
        }
    }
    stop_viewer(&rt);
    Ok(())
}

pub fn down(name: &str, link: &Link, how: run::Stop) -> Result<()> {
    link.virsh().reachable()?;
    let rt = Rt::new(name)?;
    let _lock = sys::lock_vm(&rt.p("lock"), name, run::LOCK_WAIT)?;
    if is_up(link) {
        match how {
            run::Stop::Soft(grace) => {
                ui::info(format!(
                    "shutting down {name} cleanly (forced off after {} s)…",
                    grace.as_secs()
                ));
                if !virt::shutdown(link, grace)? {
                    ui::warn(format!(
                        "{name} did not power off within {} s (it ignored the power button); it was forced off",
                        grace.as_secs()
                    ));
                }
            }
            run::Stop::Force => {
                ui::info(format!("forcing {name} off"));
                link.virsh().run(&["destroy", &link.domain])?;
            }
        }
    }
    after_stop(name, link);
    ui::info(format!("{name} is stopped"));
    Ok(())
}

/// After the domain stopped: close the window, make sure the helpers exited.
pub fn after_stop(name: &str, link: &Link) {
    if let Ok(rt) = Rt::new(name) {
        stop_viewer(&rt);
    }
    crate::hostiso::stop(name);
    // The backend exits when QEMU disconnects; make sure.
    if let Ok(scope) = link.scope() {
        let gone = sys::wait_for(Duration::from_secs(10), || {
            !units::HELPERS
                .iter()
                .any(|h| units::active(&scope, name, h, "service"))
        });
        if !gone {
            ui::warn("the GPU backend did not exit with the VM; stopping it");
            for h in units::HELPERS {
                let u = units::unit(h, name, "service");
                let _ = match scope {
                    Scope::User => sys::output("systemctl", &["--user", "stop", &u]).map(|_| ()),
                    Scope::System { .. } => sys::sudo("systemctl", &["stop", &u]),
                };
            }
        }
    }
}

pub fn status(name: &str, link: &Link) -> Result<()> {
    let state = up_state(link).unwrap_or_else(|| "not defined in libvirt".into());
    println!("{name}: {state}");
    println!(
        "  libvirt  {} domain \"{}\" on {}",
        if link.kind == Kind::Managed {
            "Conduit"
        } else {
            "attached"
        },
        link.domain,
        link.uri
    );
    if let Ok(scope) = link.scope() {
        for h in units::HELPERS {
            let sock = if units::active(&scope, name, h, "socket") {
                "listening"
            } else {
                "NOT listening"
            };
            let svc = if units::active(&scope, name, h, "service") {
                "running"
            } else {
                "not running"
            };
            println!("  {h:<9} {svc}, socket {sock}");
        }
    }
    let rt = Rt::new(name)?;
    if virt::state_is_up(&state) {
        match running_mode(&rt) {
            Some(Some(m)) => println!("  display  {m}"),
            Some(None) => println!("  display  none (headless)"),
            None => {}
        }
    }
    let st = rt.state();
    if let Some(p) = rt.pid("viewer", &st.viewer_comm) {
        println!(
            "  viewer   open (pid {p}); closing it {}",
            if st.close_stops_vm {
                "shuts the VM down"
            } else {
                "leaves the VM running"
            }
        );
    }
    if let Ok(c) = VmConfig::load(name) {
        println!("  network  {}", net::describe(&c));
        if virt::state_is_up(&state) && state != "paused" {
            let ok = run::ssh_cmd(&c, "root")
                .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=2", "true"])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            println!(
                "  guest    {}",
                if ok {
                    "reachable over ssh"
                } else {
                    "not reachable yet (it may still be booting)"
                }
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- unit helpers

/// stdout and stderr to the VM's log (the unit's own output goes to the journal).
fn log_to(file: &Path, append: bool) -> Result<()> {
    use std::os::fd::AsRawFd;
    std::fs::create_dir_all(file.parent().unwrap())?;
    let mut o = std::fs::OpenOptions::new();
    o.create(true);
    if append {
        o.append(true);
    } else {
        o.write(true).truncate(true);
    }
    let f = o
        .open(file)
        .with_context(|| format!("opening {}", file.display()))?;
    // SAFETY: dup2 onto the standard descriptors of this process.
    unsafe {
        libc::dup2(f.as_raw_fd(), 1);
        libc::dup2(f.as_raw_fd(), 2);
    }
    Ok(())
}

/// The libvirt URI a VM of Conduit's was attached through.
pub fn link_uri(name: &str) -> Result<String> {
    Ok(need_link(name)?.uri)
}

fn need_link(name: &str) -> Result<Link> {
    Link::load(name).ok_or_else(|| {
        oops(
            format!("{name} is not a libvirt VM of Conduit's"),
            format!("Remove the stale unit: systemctl --user disable --now conduit-backend@{name}.socket"),
        )
    })
}

/// `conduit _backend NAME` (conduit-backend@NAME.service): pick the display,
/// then become the backend, keeping systemd's listening socket (fd 3).
pub fn backend_exec(name: &str) -> Result<()> {
    let link = need_link(name)?;
    let rt = Rt::new(name)?;
    log_to(&logs_dir(name).join("backend.log"), false)?;
    let next = std::fs::read_to_string(rt.p(NEXT_MODE)).ok();
    let _ = std::fs::remove_file(rt.p(NEXT_MODE));
    let venus = std::fs::remove_file(rt.p(NEXT_VENUS)).is_ok();
    let mode: Option<Mode> = match next.as_deref().map(str::trim) {
        Some("none") => None,
        Some(s) if s.parse::<Mode>().is_ok() => s.parse().ok(),
        _ => Some(mode::detect().0),
    };
    std::fs::write(
        rt.p(MODE),
        mode.map(|m| m.to_string()).unwrap_or_else(|| "none".into()) + "\n",
    )?;
    let backend = Tool::Backend.require()?;
    // --venus: start the renderer here, then exec the backend. The renderer
    // stays in conduit-backend@NAME.service's cgroup, so stopping the unit
    // (the VM stopping) ends it too, and it exits by itself once the backend
    // hangs up. Its exit is reaped by systemd after the backend's.
    let venus_sock = if venus {
        Some(spawn_venus(name, &rt)?)
    } else {
        None
    };
    let mut cmd = Command::new(&backend);
    // With socket activation the backend serves fd 3; --socket only names the
    // folder its sandbox may reach (the viewer's display socket is there).
    cmd.arg("--socket")
        .arg(rt.p("gpu-libvirt.sock"))
        .args(["--caps", "graphics,video,utility,compute"])
        .arg("--trace-socket")
        .arg(crate::trace::socket(name));
    // Host suspend (docs/SUSPEND.md), when this backend build has it.
    if run::backend_takes(&backend, "--power-socket") {
        cmd.arg("--power-socket")
            .arg(crate::sleep::power_socket(name));
    }
    if let Some(s) = &venus_sock {
        cmd.arg("--venus").arg("--venus-renderer").arg(s);
        if config::venus_guest_blobs() {
            cmd.arg("--venus-guest-blobs");
        }
    }
    run::latency_args(&mut cmd);
    crate::protect::apply(&mut cmd);
    // Unset or `auto`: the backend's own `auto` (the GPU's BAR1). QEMU asks
    // the backend for the size (GET_SHMEM_CONFIG), so there is nothing else
    // to tell, and the guest driver reads it from the device.
    if let Some(mib) = config::window_mib() {
        cmd.arg("--window-mib").arg(mib.to_string());
    }
    // The boot console (attached VMs): QEMU's VNC server, which the backend
    // shows until the guest driver displays. QEMU opens it only after the
    // GPU's vhost-user handshake, i.e. after this backend started.
    if let (Some(c), Some(_)) = (&link.console, mode) {
        cmd.arg("--console-vnc").arg(c);
    }
    if let Some(m) = mode {
        cmd.arg("--display")
            .arg(m.to_string())
            .arg("--display-socket")
            .arg(rt.display_sock())
            .arg("--display-socket")
            .arg(rt.stream_sock());
        // The VM's custom modes (`conduit display`), for a backend that
        // knows the flag: an older one would refuse to start over it.
        if run::backend_takes(&backend, "--display-modes") {
            cmd.arg("--display-modes")
                .arg(crate::display::modes_file(name));
        }
    }
    let level = std::env::var("RUST_LOG").unwrap_or_else(|_| {
        if mode.is_some() {
            "info,device::display=debug".into()
        } else {
            "info".into()
        }
    });
    cmd.env("RUST_LOG", level);
    // Host isolation once the domain runs (in the background: QEMU waits
    // for this backend before it can run).
    crate::hostiso::spawn_start(name, &logs_dir(name).join("backend.log"));
    eprintln!(
        "conduit: starting the GPU backend for {name} (socket activation), display {}",
        mode.map(|m| m.to_string()).unwrap_or_else(|| "none".into())
    );
    let e = cmd.exec();
    Err(e).with_context(|| format!("could not run {}", backend.display()))
}

/// conduit-venus for a libvirt VM's backend: started, logging to
/// logs/venus.log, and listening once this returns its socket.
fn spawn_venus(name: &str, rt: &Rt) -> Result<PathBuf> {
    let bin = run::need_venus()?;
    let sock = rt.venus_sock();
    sys::clear_stale_socket(&sock)?;
    let log = logs_dir(name).join("venus.log");
    let out = std::fs::File::create(&log).with_context(|| format!("opening {}", log.display()))?;
    let mut child = run::venus_cmd(&bin, &sock)
        .stdin(std::process::Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        .spawn()
        .with_context(|| format!("could not run {}", bin.display()))?;
    eprintln!("conduit: started the Venus renderer (pid {})", child.id());
    let ok = sys::wait_for(Duration::from_secs(20), || {
        sock.exists() || !matches!(child.try_wait(), Ok(None))
    });
    if !ok || !sock.exists() {
        let _ = child.kill();
        return Err(oops(
            "the Venus renderer (conduit-venus) did not start",
            format!(
                "Its log ({}) ends with:\n{}",
                log.display(),
                sys::tail(&log, 6)
            ),
        ));
    }
    Ok(sock)
}

/// `conduit _virtiofsd NAME` (conduit-virtiofsd@NAME.service): stage the
/// NVIDIA share if needed, then become virtiofsd on systemd's socket (fd 3).
pub fn virtiofsd_exec(name: &str) -> Result<()> {
    let link = need_link(name)?;
    let logs = logs_dir(name);
    log_to(&logs.join("virtiofsd.log"), false)?;
    let share = match (link.kind, VmConfig::load(name)) {
        (Kind::Managed, Ok(c)) => run::ensure_share(&c)?,
        _ => run::ensure_share_for(None, &Link::file(name), &logs)?,
    };
    let vfsd = run::need_virtiofsd()?;
    let mut cmd = Command::new(&vfsd);
    cmd.arg("--fd=3")
        .arg(format!("--shared-dir={}", share.display()))
        .args(["--sandbox=none", "--cache=auto", "--log-level=warn"]);
    if crate::qemu::supports_readonly(&vfsd) {
        cmd.arg("--readonly");
    } else {
        eprintln!(
            "conduit: this virtiofsd has no --readonly; the NVIDIA share is writable by the VM"
        );
    }
    let e = cmd.exec();
    Err(e).with_context(|| format!("could not run {}", vfsd.display()))
}

/// `conduit _share VM:SHARE` (conduit-share@VM:SHARE.service): become virtiofsd
/// for one shared folder on systemd's socket (fd 3).
///
/// This must not fail: QEMU connects to every share socket when the VM
/// starts, and one that nobody serves stops the VM from booting. So whatever
/// is wrong with the folder (see [`crate::shares::plan_serve`]) is logged
/// and an empty read-only placeholder is served in its place. The one thing
/// it cannot work around is a missing virtiofsd, which the VM's NVIDIA share
/// needs as well.
pub fn share_exec(instance: &str) -> Result<()> {
    use crate::shares;
    let (vm, name) = instance.rsplit_once(':').unwrap_or((instance, ""));
    let valid = crate::vm::check_name(vm).is_ok() && shares::validate_name(name).is_ok();
    let (log, placeholder) = if valid {
        (
            logs_dir(vm).join(format!("share-{name}.log")),
            shares::placeholder_dir(vm, name),
        )
    } else {
        (
            paths::xdg_runtime().join("conduit/share-invalid.log"),
            paths::xdg_runtime().join("conduit/share-invalid.empty"),
        )
    };
    if let Err(e) = log_to(&log, false) {
        eprintln!("conduit: {e:#}");
    }
    let vfsd = run::need_virtiofsd()?;
    let can_ro = crate::qemu::supports_readonly(&vfsd);
    let mut plan = if valid {
        shares::plan_serve(
            vm,
            name,
            shares::load(vm),
            &shares::ServeCtx {
                can_ro,
                protect: &shares::protected(),
                placeholder: &placeholder,
                default: &shares::default_share(vm),
            },
        )
    } else {
        shares::Serve {
            dir: placeholder.clone(),
            read_only: can_ro,
            placeholder: Some(format!(
                "bad shared folder instance \"{instance}\" (VM:SHARE)"
            )),
        }
    };
    if let Some(why) = &plan.placeholder {
        eprintln!("conduit: {why}; the VM gets an empty folder in its place");
        if let Err(e) = shares::make_placeholder(&plan.dir) {
            // Still serve something: an empty folder of our own in /tmp.
            eprintln!("conduit: {e:#}");
            plan.dir = std::env::temp_dir().join(format!("conduit-share-empty-{}", paths::uid()));
            let _ = shares::make_placeholder(&plan.dir);
        }
    }
    let sandbox = if namespace_sandbox_works(&vfsd, &placeholder) {
        "--sandbox=namespace"
    } else {
        "--sandbox=none"
    };
    let mut cmd = Command::new(&vfsd);
    cmd.arg("--fd=3")
        .arg(format!("--shared-dir={}", plan.dir.display()))
        .args([sandbox, "--cache=auto", "--log-level=warn"]);
    if plan.read_only {
        cmd.arg("--readonly");
    }
    let e = cmd.exec();
    Err(e).with_context(|| format!("could not run {}", vfsd.display()))
}

/// Whether this virtiofsd can enter its namespace sandbox here: unprivileged
/// user namespaces may be off or restricted (Ubuntu's AppArmor setting). It
/// is tried for real on a scratch socket, since virtiofsd enters the sandbox
/// before it waits for QEMU: one that cannot exits at once, and one that only
/// half works (no uid map, so files would be owned by nobody) warns about
/// it. Either way the share runs with `--sandbox=none`, as you.
fn namespace_sandbox_works(vfsd: &Path, scratch: &Path) -> bool {
    let dir = scratch.with_extension("probe");
    let sock = dir.with_extension("probe.sock");
    let log = dir.with_extension("probe.log");
    let ok = probe_sandbox(vfsd, &dir, &sock, &log);
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_file(&log);
    let _ = std::fs::remove_dir(&dir);
    ok
}

fn probe_sandbox(vfsd: &Path, dir: &Path, sock: &Path, log: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let _ = std::fs::remove_file(sock);
    let Ok(out) = std::fs::File::create(log) else {
        return false;
    };
    let child = Command::new(vfsd)
        .arg(format!("--socket-path={}", sock.display()))
        .arg(format!("--shared-dir={}", dir.display()))
        .args(["--sandbox=namespace", "--log-level=warn"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(out)
        .process_group(0)
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    let exited = sys::wait_for(Duration::from_millis(700), || {
        !matches!(child.try_wait(), Ok(None))
    });
    // SAFETY: the probe's own process group (it may have forked).
    unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
    let _ = child.wait();
    sandbox_probe_ok(exited, &std::fs::read_to_string(log).unwrap_or_default())
}

/// The verdict on a namespace-sandbox probe: still running, and no warning
/// or error from virtiofsd's sandbox code.
fn sandbox_probe_ok(exited: bool, log: &str) -> bool {
    !exited
        && !log
            .lines()
            .any(|l| l.contains("sandbox") || l.contains("ERROR"))
}

/// `conduit _stopped NAME` (after the backend): refresh the boot files so a
/// kernel updated inside the VM boots next time; forget the run's display.
pub fn stopped(name: &str) -> Result<()> {
    log_to(&logs_dir(name).join("backend.log"), true)?;
    if let Ok(rt) = Rt::new(name) {
        let _ = std::fs::remove_file(rt.p(MODE));
    }
    crate::hostiso::stop(name);
    if let Some(l) = Link::load(name) {
        if l.kind == Kind::Managed {
            if let Ok(c) = VmConfig::load(name) {
                if c.kernel.is_none() {
                    match boot::resolve(&c) {
                        Ok(b) => eprintln!("conduit: next boot: {}", b.describe()),
                        Err(e) => eprintln!("conduit: could not refresh the boot files: {e:#}"),
                    }
                }
            }
        }
    }
    eprintln!("conduit: {name}'s GPU backend stopped with the VM");
    Ok(())
}

/// Every Conduit VM that libvirt knows, with its state (for `conduit list`).
pub fn state_word(name: &str) -> String {
    match Link::load(name) {
        Some(l) => l
            .virsh()
            .state(&l.domain)
            .map(|s| if s == "shut off" { "stopped".into() } else { s })
            .unwrap_or_else(|| "undefined".into()),
        None => {
            if run::is_running(name) {
                "running".into()
            } else {
                "stopped".into()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in virtiofsd: a shell script with this body.
    fn fake_vfsd(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn the_namespace_sandbox_is_used_only_when_it_really_works() {
        let d = std::env::temp_dir().join(format!("conduit-sandbox-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let scratch = d.join("share-G.empty");
        // Waits for QEMU: the sandbox is up.
        let ok = fake_vfsd(&d, "ok", "exec sleep 5");
        assert!(namespace_sandbox_works(&ok, &scratch));
        // Exits at once (no user namespaces).
        let dies = fake_vfsd(&d, "dies", "echo 'Error entering sandbox' >&2; exit 1");
        assert!(!namespace_sandbox_works(&dies, &scratch));
        // Runs, but its sandbox only half works (Ubuntu's restriction).
        let half = fake_vfsd(
            &d,
            "half",
            "echo '[WARN  virtiofsd::sandbox] Couldn'\\''t set the process uid as root: -1' >&2; exec sleep 5",
        );
        assert!(!namespace_sandbox_works(&half, &scratch));
        assert!(!namespace_sandbox_works(&d.join("missing"), &scratch));
        // The probe leaves nothing behind.
        let mut left: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["dies", "half", "ok"]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn probe_verdicts() {
        assert!(sandbox_probe_ok(false, ""));
        assert!(sandbox_probe_ok(
            false,
            "[INFO  virtiofsd] Waiting for vhost-user socket connection...\n"
        ));
        assert!(!sandbox_probe_ok(true, ""));
        assert!(!sandbox_probe_ok(
            false,
            "[ERROR virtiofsd] Error entering sandbox: EPERM\n"
        ));
    }
}
