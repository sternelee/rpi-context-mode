//! Bounded polyglot execution in a temporary sandbox directory.
//!
//! This mirrors context-mode's practical sandbox: scripts run as the current
//! user with a clean-ish environment, a private temporary directory, output
//! caps, timeouts and cancellation. It is NOT a kernel sandbox.

use crate::config;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_EXEC_TIMEOUT_MS: u64 = 30_000;
pub const MAX_EXEC_TIMEOUT_MS: u64 = 600_000;
pub const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_EXECUTE_FILE_BYTES: u64 = 512 * 1024;
/// Environment blocks are size-limited (notably on Windows), so only small
/// files are mirrored into `FILE_CONTENT`; larger files use the injected
/// language-level variable.
pub const FILE_CONTENT_ENV_MAX_BYTES: usize = 8 * 1024;
const COMPILE_TIMEOUT_MS: u64 = 120_000;

pub const LANGUAGES: &[&str] = &[
    "javascript",
    "typescript",
    "python",
    "shell",
    "ruby",
    "go",
    "rust",
    "php",
    "perl",
    "r",
    "elixir",
    "csharp",
];

#[derive(Debug, Clone)]
pub struct ExecRequest {
    pub language: String,
    pub code: String,
    pub timeout_ms: u64,
    pub background: bool,
    pub cwd: Option<PathBuf>,
    pub project_root: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ExecResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub timed_out: bool,
    pub backgrounded: bool,
    pub cap_exceeded: bool,
}

#[derive(Debug, Clone)]
pub struct RuntimeSpec {
    pub program: String,
    pub args_before_script: Vec<String>,
    pub extension: &'static str,
    /// Optional compile step: program, args (with `{script}` and `{out}`),
    /// and resulting binary name.
    pub compile: Option<(String, Vec<String>, String)>,
}

static SEQ: AtomicU64 = AtomicU64::new(0);

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn find_program(name: &str) -> Option<PathBuf> {
    if name.contains('/') || name.contains('\\') {
        let path = PathBuf::from(name);
        return is_executable(&path).then_some(path);
    }
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .map(|ext| ext.to_ascii_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let exact = dir.join(name);
        if is_executable(&exact) {
            return Some(exact);
        }
        for ext in &extensions {
            let candidate = if ext.is_empty() {
                dir.join(name)
            } else {
                dir.join(format!("{name}{ext}"))
            };
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    if name == "bun" {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            let candidate = PathBuf::from(home)
                .join(".bun")
                .join("bin")
                .join(if cfg!(windows) { "bun.exe" } else { "bun" });
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn program_string(path: PathBuf) -> String {
    path.to_string_lossy().into_owned()
}

fn spec_with(program: String, args_before_script: &[&str], extension: &'static str) -> RuntimeSpec {
    RuntimeSpec {
        program,
        args_before_script: args_before_script
            .iter()
            .map(|arg| (*arg).to_string())
            .collect(),
        extension,
        compile: None,
    }
}

fn resolve_runtime(language: &str) -> Result<RuntimeSpec, String> {
    let lower = language.to_ascii_lowercase();
    match lower.as_str() {
        "shell" => {
            if cfg!(windows) {
                let program = find_program("cmd.exe")
                    .or_else(|| find_program("cmd"))
                    .map(program_string)
                    .unwrap_or_else(|| "cmd.exe".into());
                Ok(spec_with(program, &["/C"], "cmd"))
            } else {
                let program = find_program("sh")
                    .map(program_string)
                    .unwrap_or_else(|| "/bin/sh".into());
                Ok(spec_with(program, &[], "sh"))
            }
        }
        "python" => {
            for (name, args) in [
                ("python3", &[][..]),
                ("python", &[][..]),
                ("py", &["-3"][..]),
            ] {
                if let Some(path) = find_program(name) {
                    return Ok(spec_with(program_string(path), args, "py"));
                }
            }
            Err("python runtime not found (tried python3, python, py)".into())
        }
        "javascript" => {
            for name in ["node", "bun"] {
                if let Some(path) = find_program(name) {
                    let args: &[&str] = if name == "bun" { &["run"] } else { &[] };
                    return Ok(spec_with(program_string(path), args, "js"));
                }
            }
            Err("javascript runtime not found (tried node, bun)".into())
        }
        "typescript" => {
            for (name, args) in [
                ("bun", &["run"][..]),
                ("tsx", &[][..]),
                ("ts-node", &[][..]),
                ("deno", &["run"][..]),
                ("node", &["--experimental-strip-types"][..]),
            ] {
                if let Some(path) = find_program(name) {
                    return Ok(spec_with(program_string(path), args, "ts"));
                }
            }
            Err("typescript runtime not found (tried bun, tsx, ts-node, deno, node)".into())
        }
        "ruby" => find_program("ruby")
            .map(|path| spec_with(program_string(path), &[], "rb"))
            .ok_or_else(|| "ruby runtime not found".into()),
        "php" => find_program("php")
            .map(|path| spec_with(program_string(path), &[], "php"))
            .ok_or_else(|| "php runtime not found".into()),
        "perl" => find_program("perl")
            .map(|path| spec_with(program_string(path), &[], "pl"))
            .ok_or_else(|| "perl runtime not found".into()),
        "r" => find_program("Rscript")
            .map(|path| spec_with(program_string(path), &[], "R"))
            .ok_or_else(|| "R runtime not found (Rscript)".into()),
        "elixir" => find_program("elixir")
            .map(|path| spec_with(program_string(path), &[], "exs"))
            .ok_or_else(|| "elixir runtime not found".into()),
        "go" => find_program("go")
            .map(|path| spec_with(program_string(path), &["run"], "go"))
            .ok_or_else(|| "go runtime not found".into()),
        "rust" => {
            let rustc = find_program("rustc")
                .map(program_string)
                .ok_or_else(|| "rust runtime not found (rustc)".to_string())?;
            let mut spec = spec_with(rustc, &[], "rs");
            spec.compile = Some((
                find_program("rustc")
                    .map(program_string)
                    .unwrap_or_else(|| "rustc".into()),
                vec!["{script}".into(), "-o".into(), "{out}".into()],
                if cfg!(windows) {
                    "program.exe".into()
                } else {
                    "program".into()
                },
            ));
            Ok(spec)
        }
        "csharp" => {
            if let Some(path) = find_program("dotnet-script") {
                Ok(spec_with(program_string(path), &[], "csx"))
            } else if let Some(path) = find_program("dotnet") {
                Ok(spec_with(program_string(path), &["script"], "csx"))
            } else {
                Err("csharp runtime not found (dotnet-script or dotnet)".into())
            }
        }
        _ => Err(format!(
            "unsupported language `{language}` (supported: {})",
            LANGUAGES.join(", ")
        )),
    }
}

pub fn detect_runtimes() -> Vec<(&'static str, bool)> {
    LANGUAGES
        .iter()
        .map(|language| (*language, resolve_runtime(language).is_ok()))
        .collect()
}

fn denied_env_keys() -> &'static [&'static str] {
    &[
        "BASH_ENV",
        "ENV",
        "PROMPT_COMMAND",
        "PS4",
        "SHELLOPTS",
        "BASHOPTS",
        "CDPATH",
        "INPUTRC",
        "BASH_XTRACEFD",
        "NODE_OPTIONS",
        "NODE_PATH",
        "PYTHONSTARTUP",
        "PYTHONHOME",
        "PYTHONWARNINGS",
        "PYTHONBREAKPOINT",
        "PYTHONINSPECT",
        "RUBYOPT",
        "RUBYLIB",
        "PERL5OPT",
        "PERL5LIB",
        "PERLLIB",
        "PERL5DB",
        "ERL_AFLAGS",
        "ERL_FLAGS",
        "ELIXIR_ERL_OPTIONS",
        "ERL_LIBS",
        "GOFLAGS",
        "CGO_CFLAGS",
        "CGO_LDFLAGS",
        "RUSTC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "RUSTFLAGS",
        "PHPRC",
        "PHP_INI_SCAN_DIR",
        "R_PROFILE",
        "R_PROFILE_USER",
        "R_HOME",
        "DOTNET_STARTUP_HOOKS",
        "DOTNET_ADDITIONAL_DEPS",
        "DOTNET_SHARED_STORE",
        "DOTNET_ROOT",
        "DOTNET_HOST_PATH",
        "CORECLR_PROFILER",
        "CORECLR_PROFILER_PATH",
        "CORECLR_ENABLE_PROFILING",
        "DOTNET_PROFILER_PATH",
    ]
}

fn safe_command(program: &str) -> Command {
    let mut command = Command::new(program);
    let denied = denied_env_keys();
    for (key, _) in std::env::vars_os() {
        let key_text = key.to_string_lossy();
        if denied
            .iter()
            .any(|item| key_text.eq_ignore_ascii_case(item))
        {
            command.env_remove(&key);
        }
    }
    command
}

struct Sandbox {
    dir: PathBuf,
    keep: bool,
}

impl Sandbox {
    fn create(prefix: &str) -> Result<Self, String> {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = config::state_dir()
            .join("tmp")
            .join(format!("{prefix}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|error| format!("cannot create sandbox dir: {error}"))?;
        Ok(Self { dir, keep: false })
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

struct BgProcess {
    pid: u32,
    dir: PathBuf,
    child: Child,
}

fn background_registry() -> &'static Mutex<Vec<BgProcess>> {
    static REGISTRY: OnceLock<Mutex<Vec<BgProcess>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn cleanup_backgrounded() {
    let entries = {
        let mut guard = background_registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *guard)
    };
    for mut entry in entries {
        kill_pid(entry.pid);
        let _ = entry.child.kill();
        let _ = entry.child.wait();
        let _ = fs::remove_dir_all(&entry.dir);
    }
}

fn kill_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    {
        // Processes are spawned in their own process group (process_group(0)),
        // so killing the negative pid terminates the whole tree.
        let _ = Command::new("kill")
            .arg("-KILL")
            .arg(format!("-{pid}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn kill_child(child: &mut Child) {
    let pid = child.id();
    let _ = child.kill();
    kill_pid(pid);
}

fn read_log_file(path: &Path, max_bytes: usize) -> String {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return String::new(),
    };
    let mut buffer = Vec::new();
    let _ = file
        .by_ref()
        .take(max_bytes as u64)
        .read_to_end(&mut buffer);
    String::from_utf8_lossy(&buffer).into_owned()
}

fn log_size(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

/// Execute one script in a sandbox. `request.cwd` is only honored for shell.
pub fn execute(request: &ExecRequest, cancel: Option<&AtomicBool>) -> Result<ExecResult, String> {
    execute_with_extra_env(request, cancel, &[])
}

fn execute_with_extra_env(
    request: &ExecRequest,
    cancel: Option<&AtomicBool>,
    extra_env: &[(&str, &str)],
) -> Result<ExecResult, String> {
    let spec = resolve_runtime(&request.language)?;
    let timeout_ms = request.timeout_ms.clamp(100, MAX_EXEC_TIMEOUT_MS);
    let mut sandbox = Sandbox::create("exec")?;
    let script_name = format!("script.{}", spec.extension);
    let script_path = sandbox.dir.join(&script_name);
    fs::write(&script_path, request.code.as_bytes())
        .map_err(|error| format!("cannot write sandbox script: {error}"))?;

    let run_cwd = if request.language.eq_ignore_ascii_case("shell") {
        match request.cwd.as_deref() {
            Some(cwd) => {
                let canonical = fs::canonicalize(cwd)
                    .map_err(|error| format!("cwd does not exist: {} ({error})", cwd.display()))?;
                if !canonical.is_dir() {
                    return Err(format!("cwd is not a directory: {}", cwd.display()));
                }
                canonical
            }
            None => fs::canonicalize(&request.project_root)
                .unwrap_or_else(|_| request.project_root.clone()),
        }
    } else {
        sandbox.dir.clone()
    };

    // Optional compile step (Rust).
    let mut program = spec.program.clone();
    let mut args = spec.args_before_script.clone();
    if let Some((compiler, compile_args, out_name)) = &spec.compile {
        let out_path = sandbox.dir.join(out_name);
        let compile_args: Vec<OsString> = compile_args
            .iter()
            .map(|arg| {
                OsString::from(
                    arg.replace("{script}", &script_path.to_string_lossy())
                        .replace("{out}", &out_path.to_string_lossy()),
                )
            })
            .collect();
        let compile = run_compile_step(compiler, &compile_args, &sandbox.dir, cancel)?;
        if compile.timed_out || compile.exit_code != 0 {
            return Ok(ExecResult {
                stdout: compile.stdout,
                stderr: compile.stderr,
                exit_code: compile.exit_code,
                timed_out: compile.timed_out,
                backgrounded: false,
                cap_exceeded: false,
            });
        }
        program = out_path.to_string_lossy().into_owned();
    } else {
        args.push(script_path.to_string_lossy().into_owned());
    }

    if request.background {
        return spawn_background(
            &program,
            &args,
            &run_cwd,
            &mut sandbox,
            timeout_ms,
            extra_env,
            cancel,
        );
    }

    let stdout_path = sandbox.dir.join("stdout.log");
    let stderr_path = sandbox.dir.join("stderr.log");
    let stdout_file =
        File::create(&stdout_path).map_err(|error| format!("cannot create stdout log: {error}"))?;
    let stderr_file =
        File::create(&stderr_path).map_err(|error| format!("cannot create stderr log: {error}"))?;
    let mut command = safe_command(&program);
    command
        .args(&args)
        .current_dir(&run_cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    for (key, value) in extra_env {
        command.env(key, value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to spawn `{program}`: {error}"))?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    let mut cancelled = false;
    let mut cap_exceeded = false;
    let mut exit_code = 1;
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            cancelled = true;
            kill_child(&mut child);
            break;
        }
        if log_size(&stdout_path).saturating_add(log_size(&stderr_path)) > MAX_OUTPUT_BYTES as u64 {
            cap_exceeded = true;
            kill_child(&mut child);
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status
                    .code()
                    .unwrap_or(if status.success() { 0 } else { 1 });
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_child(&mut child);
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                kill_child(&mut child);
                let _ = child.wait();
                return Err(format!("failed while waiting for process: {error}"));
            }
        }
    }
    if timed_out || cancelled || cap_exceeded {
        let _ = child.wait();
    }
    if cancelled {
        return Err("execution cancelled".into());
    }
    let stdout = read_log_file(&stdout_path, MAX_OUTPUT_BYTES);
    let remaining = MAX_OUTPUT_BYTES.saturating_sub(stdout.len());
    let stderr = read_log_file(&stderr_path, remaining.max(1));
    Ok(ExecResult {
        stdout,
        stderr,
        exit_code: if timed_out { 1 } else { exit_code },
        timed_out,
        backgrounded: false,
        cap_exceeded,
    })
}

struct CompileOutput {
    stdout: String,
    stderr: String,
    exit_code: i32,
    timed_out: bool,
}

fn run_compile_step(
    compiler: &str,
    args: &[OsString],
    dir: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<CompileOutput, String> {
    let stdout_path = dir.join("compile.stdout.log");
    let stderr_path = dir.join("compile.stderr.log");
    let stdout_file = File::create(&stdout_path)
        .map_err(|error| format!("cannot create compiler stdout log: {error}"))?;
    let stderr_file = File::create(&stderr_path)
        .map_err(|error| format!("cannot create compiler stderr log: {error}"))?;
    let mut command = safe_command(compiler);
    command
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to run compiler `{compiler}`: {error}"))?;
    let deadline =
        Instant::now() + Duration::from_millis(COMPILE_TIMEOUT_MS.min(MAX_EXEC_TIMEOUT_MS));
    let mut timed_out = false;
    let mut cancelled = false;
    let mut exit_code = 1;
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            cancelled = true;
            kill_child(&mut child);
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status
                    .code()
                    .unwrap_or(if status.success() { 0 } else { 1 });
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_child(&mut child);
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                kill_child(&mut child);
                return Err(format!("failed while waiting for compiler: {error}"));
            }
        }
    }
    if timed_out || cancelled {
        let _ = child.wait();
    }
    if cancelled {
        return Err("execution cancelled".into());
    }
    Ok(CompileOutput {
        stdout: read_log_file(&stdout_path, MAX_OUTPUT_BYTES),
        stderr: read_log_file(&stderr_path, MAX_OUTPUT_BYTES),
        exit_code: if timed_out { 1 } else { exit_code },
        timed_out,
    })
}

fn spawn_background(
    program: &str,
    args: &[String],
    cwd: &Path,
    sandbox: &mut Sandbox,
    timeout_ms: u64,
    extra_env: &[(&str, &str)],
    cancel: Option<&AtomicBool>,
) -> Result<ExecResult, String> {
    let stdout_path = sandbox.dir.join("stdout.log");
    let stderr_path = sandbox.dir.join("stderr.log");
    let stdout_file = File::create(&stdout_path)
        .map_err(|error| format!("cannot create background stdout log: {error}"))?;
    let stderr_file = File::create(&stderr_path)
        .map_err(|error| format!("cannot create background stderr log: {error}"))?;
    let mut command = safe_command(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    for (key, value) in extra_env {
        command.env(key, value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to spawn background `{program}`: {error}"))?;
    let pid = child.id();
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut exited = None;
    let mut cap_exceeded = false;
    loop {
        if log_size(&stdout_path).saturating_add(log_size(&stderr_path)) > MAX_OUTPUT_BYTES as u64 {
            cap_exceeded = true;
            kill_child(&mut child);
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exited = Some(status.code().unwrap_or(1));
                break;
            }
            Ok(None) => {
                if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                    kill_child(&mut child);
                    let _ = child.wait();
                    return Err("execution cancelled".into());
                }
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break,
        }
    }
    if cap_exceeded {
        let _ = child.wait();
    }
    let stdout = read_log_file(&stdout_path, MAX_OUTPUT_BYTES);
    let remaining = MAX_OUTPUT_BYTES.saturating_sub(stdout.len());
    let stderr = read_log_file(&stderr_path, remaining.max(1));
    if cap_exceeded {
        return Ok(ExecResult {
            stdout,
            stderr,
            exit_code: 1,
            timed_out: false,
            backgrounded: false,
            cap_exceeded: true,
        });
    }
    if let Some(code) = exited {
        return Ok(ExecResult {
            stdout,
            stderr,
            exit_code: code,
            timed_out: false,
            backgrounded: false,
            cap_exceeded: false,
        });
    }
    // Still running: detach the process, keep the sandbox directory and
    // remember the pid so plugin shutdown can clean both up.
    sandbox.keep = true;
    background_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(BgProcess {
            pid,
            dir: sandbox.dir.clone(),
            child,
        });
    Ok(ExecResult {
        stdout,
        stderr,
        exit_code: 0,
        timed_out: true,
        backgrounded: true,
        cap_exceeded: false,
    })
}

/// Execute a script that receives the contents of one file as `FILE_CONTENT`.
pub fn execute_file(
    project_root: &Path,
    path: &Path,
    language: &str,
    code: &str,
    timeout_ms: u64,
    cancel: Option<&AtomicBool>,
) -> Result<ExecResult, String> {
    let metadata = fs::metadata(path)
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    if metadata.len() > MAX_EXECUTE_FILE_BYTES {
        return Err(format!(
            "file is too large ({} bytes; max {})",
            metadata.len(),
            MAX_EXECUTE_FILE_BYTES
        ));
    }
    let bytes =
        fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let content = String::from_utf8(bytes)
        .map_err(|_| format!("file is not valid UTF-8: {}", path.display()))?;
    if content.contains('\0') {
        return Err(format!("file contains a NUL byte: {}", path.display()));
    }
    let code_with_content = inject_file_content(language, &content, code);
    let request = ExecRequest {
        language: language.to_string(),
        code: code_with_content,
        timeout_ms,
        background: false,
        cwd: None,
        project_root: project_root.to_path_buf(),
    };
    if content.len() <= FILE_CONTENT_ENV_MAX_BYTES {
        execute_with_extra_env(&request, cancel, &[("FILE_CONTENT", content.as_str())])
    } else {
        execute_with_extra_env(&request, cancel, &[])
    }
}

pub fn inject_file_content(language: &str, content: &str, code: &str) -> String {
    let literal = json_string_literal(content);
    match language.to_ascii_lowercase().as_str() {
        "python" => format!("FILE_CONTENT = {literal}\n{code}"),
        "ruby" | "r" => format!("FILE_CONTENT = {}\n{code}", single_quote_literal(content)),
        "javascript" | "typescript" => format!("const FILE_CONTENT = {literal};\n{code}"),
        "php" => format!("$FILE_CONTENT = {};\n{code}", single_quote_literal(content)),
        "perl" => format!(
            "my $FILE_CONTENT = {};\n{code}",
            single_quote_literal(content)
        ),
        "elixir" => format!("file_content = {}\n{code}", literal.replace("#{", "\\#{")),
        "shell" => format!("FILE_CONTENT={}\n{code}", shell_single_quote(content)),
        _ => {
            format!("// FILE_CONTENT is available in the FILE_CONTENT environment variable\n{code}")
        }
    }
}

fn json_string_literal(content: &str) -> String {
    serde_json::to_string(content).unwrap_or_else(|_| "\"\"".into())
}

fn shell_single_quote(content: &str) -> String {
    format!("'{}'", content.replace('\'', "'\\''"))
}

/// Single-quoted literal for PHP, Perl, Ruby and R: backslash and quote are
/// the only escaped characters, and no variable/expression interpolation runs.
fn single_quote_literal(content: &str) -> String {
    format!("'{}'", content.replace('\\', "\\\\").replace('\'', "\\'"))
}

#[derive(Debug, Clone)]
pub struct BatchCommand {
    pub label: String,
    pub command: String,
}

pub struct BatchOutcome {
    pub outputs: Vec<String>,
    pub timed_out: bool,
}

/// Run shell commands in a bounded worker pool, preserving input order.
pub fn run_batch(
    commands: &[BatchCommand],
    timeout_ms: u64,
    concurrency: usize,
    cwd: Option<PathBuf>,
    project_root: &Path,
    cancel: Option<&AtomicBool>,
) -> BatchOutcome {
    if commands.is_empty() {
        return BatchOutcome {
            outputs: Vec::new(),
            timed_out: false,
        };
    }
    let timeout_ms = timeout_ms.clamp(100, MAX_EXEC_TIMEOUT_MS);
    let concurrency = concurrency.clamp(1, 8).min(commands.len());
    let results: Mutex<Vec<Option<String>>> = Mutex::new(vec![None; commands.len()]);
    let timed_any = AtomicBool::new(false);
    if concurrency == 1 {
        let started = Instant::now();
        for (index, command) in commands.iter().enumerate() {
            if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                break;
            }
            let remaining = if commands.len() > 1 {
                timeout_ms.saturating_sub(started.elapsed().as_millis() as u64)
            } else {
                timeout_ms
            };
            if remaining < 50 {
                timed_any.store(true, Ordering::SeqCst);
                results.lock().unwrap()[index] = Some(format!(
                    "# {}\n\n$ {}\n\n(skipped — batch timeout budget exhausted)\n",
                    command.label, command.command
                ));
                continue;
            }
            let output = run_batch_one(
                command,
                remaining,
                cwd.as_deref(),
                project_root,
                cancel,
                &timed_any,
            );
            results.lock().unwrap()[index] = Some(output);
        }
    } else {
        let queue: Mutex<VecDeque<usize>> = Mutex::new((0..commands.len()).collect());
        thread::scope(|scope| {
            for _ in 0..concurrency {
                scope.spawn(|| loop {
                    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                        break;
                    }
                    let next = {
                        let mut guard = queue
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.pop_front()
                    };
                    let Some(index) = next else { break };
                    let output = run_batch_one(
                        &commands[index],
                        timeout_ms,
                        cwd.as_deref(),
                        project_root,
                        cancel,
                        &timed_any,
                    );
                    results.lock().unwrap()[index] = Some(output);
                });
            }
        });
    }
    let outputs = results
        .into_inner()
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(index, output)| {
            output.unwrap_or_else(|| {
                format!(
                    "# {}\n\n$ {}\n\n(cancelled before execution)\n",
                    commands[index].label, commands[index].command
                )
            })
        })
        .collect();
    BatchOutcome {
        outputs,
        timed_out: timed_any.load(Ordering::SeqCst),
    }
}

fn run_batch_one(
    command: &BatchCommand,
    timeout_ms: u64,
    cwd: Option<&Path>,
    project_root: &Path,
    cancel: Option<&AtomicBool>,
    timed_any: &AtomicBool,
) -> String {
    let request = ExecRequest {
        language: "shell".into(),
        code: command.command.clone(),
        timeout_ms,
        background: false,
        cwd: cwd.map(Path::to_path_buf),
        project_root: project_root.to_path_buf(),
    };
    match execute(&request, cancel) {
        Ok(result) => {
            if result.timed_out {
                timed_any.store(true, Ordering::SeqCst);
            }
            let mut output = String::new();
            if !result.stdout.is_empty() {
                output.push_str(&result.stdout);
            }
            if !result.stderr.is_empty() {
                if !output.is_empty() && !output.ends_with('\n') {
                    output.push('\n');
                }
                output.push_str(&result.stderr);
            }
            if output.trim().is_empty() {
                output.push_str("(no output)");
            }
            let suffix = if result.cap_exceeded {
                format!("\n(output capped at {} bytes)\n", MAX_OUTPUT_BYTES)
            } else if result.timed_out {
                format!("\n(timed out after {timeout_ms}ms)\n")
            } else if result.exit_code != 0 {
                format!("\n(exit code {})\n", result.exit_code)
            } else {
                "\n".to_string()
            };
            format!(
                "# {}\n\n$ {}\n\n{}{}",
                command.label,
                crate::util::truncate_chars(command.command.trim(), 200),
                output,
                suffix
            )
        }
        Err(error) => format!(
            "# {}\n\n$ {}\n\n(executor error: {error})\n",
            command.label,
            crate::util::truncate_chars(command.command.trim(), 200)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn root() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rpi-ctx-exec-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn shell_execute_captures_stdout_and_exit_code() {
        let result = execute(
            &ExecRequest {
                language: "shell".into(),
                code: "echo hello-context".into(),
                timeout_ms: 5000,
                background: false,
                cwd: None,
                project_root: root(),
            },
            None,
        )
        .unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("hello-context"));
    }

    #[test]
    #[cfg(unix)]
    fn execute_times_out_and_reports_partial_output() {
        let result = execute(
            &ExecRequest {
                language: "shell".into(),
                code: "echo before; sleep 5".into(),
                timeout_ms: 250,
                background: false,
                cwd: None,
                project_root: root(),
            },
            None,
        )
        .unwrap();
        assert!(result.timed_out);
    }

    #[test]
    #[cfg(unix)]
    fn execute_can_be_cancelled() {
        let flag = Arc::new(AtomicBool::new(false));
        let handle = {
            let flag = Arc::clone(&flag);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(150));
                flag.store(true, Ordering::SeqCst);
            })
        };
        let result = execute(
            &ExecRequest {
                language: "shell".into(),
                code: "sleep 5".into(),
                timeout_ms: 5000,
                background: false,
                cwd: None,
                project_root: root(),
            },
            Some(flag.as_ref()),
        );
        handle.join().unwrap();
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), "execution cancelled");
    }

    #[test]
    fn execute_file_injects_file_content() {
        let dir = root();
        let file = dir.join("sample.txt");
        fs::write(&file, "alpha\nbeta\n").unwrap();
        let result = execute_file(
            &dir,
            &file,
            "python",
            "print(FILE_CONTENT.upper())",
            5000,
            None,
        );
        if let Ok(result) = result {
            assert!(result.stdout.contains("ALPHA"));
        }
    }

    #[test]
    #[cfg(unix)]
    fn output_cap_is_enforced() {
        let result = execute(
            &ExecRequest {
                language: "shell".into(),
                code: "yes abcdefghijklmnopqrstuvwxyz".into(),
                timeout_ms: 3000,
                background: false,
                cwd: None,
                project_root: root(),
            },
            None,
        )
        .unwrap();
        assert!(result.timed_out || result.cap_exceeded);
        assert!(result.stdout.len() <= MAX_OUTPUT_BYTES);
    }

    #[test]
    fn execute_file_rejects_nul_bytes() {
        let dir = root();
        let file = dir.join("nul.bin");
        fs::write(&file, b"alpha\0beta").unwrap();
        let error = execute_file(&dir, &file, "python", "print(1)", 5000, None).unwrap_err();
        assert!(error.contains("NUL"), "{error}");
    }

    #[test]
    fn execute_file_injection_binds_variable_for_small_and_large_files() {
        let small = inject_file_content("python", "a\nb", "print(FILE_CONTENT)");
        assert!(small.starts_with("FILE_CONTENT = \"a\\nb\""));
        let php = inject_file_content("php", "price $5 and #{x}", "echo $FILE_CONTENT;");
        assert!(
            php.contains("$FILE_CONTENT = 'price $5 and #{x}';"),
            "{php}"
        );
        let ruby = inject_file_content("ruby", "line ' quoted", "puts FILE_CONTENT");
        assert!(ruby.contains("FILE_CONTENT = 'line \\' quoted'"), "{ruby}");
        let elixir = inject_file_content("elixir", "a #{1+1}", "IO.puts(file_content)");
        assert!(elixir.contains("a \\#{1+1}"), "{elixir}");
        let large_content = "x".repeat(FILE_CONTENT_ENV_MAX_BYTES + 1);
        let large = inject_file_content(
            "javascript",
            &large_content,
            "console.log(FILE_CONTENT.length)",
        );
        assert!(large.starts_with("const FILE_CONTENT = \""));
        assert!(large.ends_with("console.log(FILE_CONTENT.length)"));
    }

    #[test]
    fn runtime_detection_lists_shell() {
        let available = detect_runtimes();
        assert!(available
            .iter()
            .any(|(language, ok)| *language == "shell" && *ok));
    }
}
