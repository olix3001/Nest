//! Turning object files into a program.
//!
//! **This is not a backend's job**, which is why it is here and not behind the
//! [`Codegen`](super::Codegen) trait. A backend answers what machine this is and
//! writes one object; what to do with several objects afterwards is the same
//! question on every target and is answered by a tool this compiler does not
//! ship. So `nestc` does what every other compiler that is not a linker does: it
//! invokes the platform's C compiler as the **linker driver**, because that is
//! the program that knows where `crt1.o` is, which libraries the system needs,
//! and what a dynamic loader on this platform is called.
//!
//! Three archives come along with it, built beside the compiler (`build.rs`):
//!
//! - the **builtins** (`runtime/nest_builtins.c`), which generated code calls
//!   for what no instruction does, on every link;
//! - the **runtime** (`runtime/nest_runtime.c`), which `std` is built on, on the link of a program built with `std`;
//! - `memcpy` and its siblings (`runtime/nest_mem.c`), on the link of a program
//!   with **no C library**: one built with `--no-std` that names its own entry
//!   point, which is linked without the C library's startup or the library
//!   itself. macOS is the exception, and says so below.
//!
//! The **standard library** is a package a build tool resolves, and nothing here
//! knows its name.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Where the runtime archive `build.rs` produced ended up, if it produced one.
const RUNTIME: Option<&str> = option_env!("NEST_RUNTIME_LIB");

/// The builtins archive `build.rs` produced, if it did.
const BUILTINS: Option<&str> = option_env!("NEST_BUILTINS_LIB");

/// The `memcpy` archive `build.rs` produced, if it did.
const MEM: Option<&str> = option_env!("NEST_MEM_LIB");

/// What a link needs beyond the objects: the tool, the runtime, and whatever
/// the person invoking it knows that this compiler does not.
///
/// These are `-C` keys the **driver** reads rather than fields on
/// [`Options`](crate::common::options::Options), for the same reason `-C backend=`
/// is: no pass reads them. Nothing about the program being compiled changes
/// because a different linker will be run afterwards.
#[derive(Debug, Clone)]
pub struct LinkOptions {
    /// `-C linker=` — the linker *driver*, `cc` by default (`clang` on Windows).
    pub linker: String,
    /// `-C partial-linker=` — the tool that merges several objects into one
    /// (`ld -r`, a *partial* or *relocatable* link). It is not the same tool as
    /// `linker`: that one is a C compiler being asked to find `crt1.o` and the
    /// system libraries, and this one must do no such thing.
    pub partial_linker: String,
    /// `-C link-arg=` — one extra argument, repeatable, passed through in the
    /// order given, for whatever this compiler has no spelling of its own for.
    pub args: Vec<String>,
    /// `-l <name>` — a C library to link against, by the name the linker knows
    /// it by: `-l m`, `-lsfml-graphics`. What a program that declares a symbol
    /// `extern("c")` needs, so it has a spelling of its own rather than an
    /// argument passed blindly through.
    pub libs: Vec<String>,
    /// `--link-search <dir>` — a directory to look for those libraries in.
    ///
    /// Not `-L`, which this compiler already spends on *package* search paths.
    /// The name is the one a build script's `twig:link-search` directive will
    /// carry, so the two agree.
    pub search: Vec<PathBuf>,
    /// `-C runtime=` — the runtime archive or object, overriding the one built
    /// beside the compiler. A cross-compilation needs this, because the runtime
    /// built here is for the host.
    pub runtime: Option<PathBuf>,
    /// Whether the program is built with `std`, and so linked with the runtime
    /// and the collector it is built on.
    pub std_runtime: bool,
    /// The program's own entry point — the symbol of the function claiming
    /// `#lang("start")` — when it names one. It is then the first code to run,
    /// with no C startup before it, and a program built with `--no-std` is
    /// linked without the C library too.
    pub entry: Option<String>,
    /// Whether the program is for Windows, whose linker (MSVC's, driven by
    /// clang) takes other flags than `ld` and whose executables end in `.exe`.
    /// The host's answer by default; the driver sets the target's.
    pub windows: bool,
}

impl Default for LinkOptions {
    fn default() -> Self {
        LinkOptions {
            // Windows has no `cc`: clang is the C compiler there that drives
            // the MSVC linker the way `cc` drives `ld` elsewhere.
            linker: if cfg!(windows) { "clang" } else { "cc" }.to_string(),
            partial_linker: "ld".to_string(),
            args: Vec::new(),
            libs: Vec::new(),
            search: Vec::new(),
            runtime: None,
            std_runtime: true,
            entry: None,
            windows: cfg!(windows),
        }
    }
}

/// The runtime archive `build.rs` produced, if it produced one and it is still
/// there.
///
/// Public because a test that links a program has to be able to say "not on this
/// machine" rather than fail: the runtime needs a C compiler at build time, and
/// the compiler itself does not.
pub fn built_runtime() -> Option<PathBuf> {
    crate::common::install::shipped("libnest_runtime.a")
        .or_else(|| RUNTIME.map(PathBuf::from).filter(|p| p.exists()))
}

impl LinkOptions {
    /// The runtime to link, or the reason there is none.
    ///
    /// A missing runtime is an error **here**, at the link, rather than at the
    /// build of the compiler: a `nestc` that cannot link is still a `nestc` that
    /// compiles, dumps and emits objects, and the machine that built it may not
    /// be the machine that needed a C compiler.
    fn runtime_path(&self) -> Result<PathBuf, String> {
        if let Some(p) = &self.runtime {
            return Ok(p.clone());
        }
        built_runtime().ok_or_else(|| {
            "no runtime to link: `nest_runtime.c` was not built beside this compiler.\n\
             Build it and pass it with `-C runtime=<path>`, or emit an object with \
             `--emit obj` and link it yourself"
                .to_string()
        })
    }
}

/// Merge several objects into one at `out`, with a **partial link**.
///
/// A codegen unit is a unit of *work* (§11), not an artifact: splitting a
/// program into four is how four cores compile it, and nothing downstream
/// should have to learn that a program is four files today and three tomorrow.
/// So `--emit obj` produces one object however many units were used, and this is
/// what makes that true — `ld -r`, which resolves what it can between the inputs
/// and leaves the rest for the real link.
pub fn combine(objects: &[PathBuf], out: &Path, options: &LinkOptions) -> Result<(), String> {
    let status = Command::new(&options.partial_linker)
        .arg("-r")
        .args(objects)
        .arg("-o")
        .arg(out)
        .status()
        .map_err(|e| {
            format!(
                "cannot run `{}` to merge {} objects: {e}\nset another with `-C partial-linker=<path>`",
                options.partial_linker,
                objects.len()
            )
        })?;
    if !status.success() {
        return Err(format!("`{} -r` failed: {status}", options.partial_linker));
    }
    Ok(())
}

/// An archive an installed compiler ships, or the one `build.rs` produced.
fn built(name: &str, at_build: Option<&str>) -> Option<PathBuf> {
    crate::common::install::shipped(name)
        .or_else(|| at_build.map(PathBuf::from).filter(|p| p.exists()))
}

/// Link `objects` into an executable at `out`.
///
/// The linker's own output is **not** rewrapped in this compiler's voice: a
/// linker's diagnostics are already addressed to a person, and restating them
/// would only hide which tool actually failed. It is passed through as it
/// came.
pub fn link(objects: &[PathBuf], out: &Path, options: &LinkOptions) -> Result<(), String> {
    let mut command = Command::new(&options.linker);
    command.args(objects);
    if options.std_runtime {
        command.arg(options.runtime_path()?);
    }
    if let Some(builtins) = built("libnest_builtins.a", BUILTINS) {
        command.arg(builtins);
    }
    if options.windows && options.entry.is_none() {
        // What `libgcc` is elsewhere: the arithmetic no instruction does that
        // LLVM lowers to calls (`__extendhfsf2` for an `f16`, and kin). MSVC's
        // libraries have none of it; clang's own builtins do.
        command.arg("-rtlib=compiler-rt");
    }
    if let Some(entry) = &options.entry {
        if options.windows {
            // No C runtime: the entry is the image's, and a console program's.
            // `nest_mem` brings what the C library would have (`memcpy`,
            // `_fltused`, `__chkstk`), and clang's builtins the arithmetic —
            // named by path, since `-nostdlib` leaves out the `-rtlib` one.
            // `/nodefaultlib` keeps the libraries the runtime's own objects
            // ask for by name out too.
            command.args(["-nostdlib", "-Wl,/nodefaultlib", "-Wl,/subsystem:console"]);
            command.arg(format!("-Wl,/entry:{entry}"));
            if let Some(mem) = built("libnest_mem.a", MEM) {
                command.arg(mem);
            }
            if let Some(rt) = compiler_rt(&options.linker) {
                command.arg(rt);
            }
        } else if cfg!(target_os = "macos") {
            // Every macOS executable links `libSystem`, and the kernel starts
            // none without it: only the entry changes. A C symbol there carries
            // a leading underscore the program's name does not.
            command.arg(format!("-Wl,-e,_{entry}"));
        } else {
            // No C startup and no C library: the program's entry is the first
            // code to run. What the C library would have supplied that
            // generated code calls is `nest_mem`, and `libgcc` the 128-bit
            // arithmetic the builtins lower to.
            command.args(["-nostdlib", "-static"]);
            command.arg(format!("-Wl,-e,{entry}"));
            if let Some(mem) = built("libnest_mem.a", MEM) {
                command.arg(mem);
            }
            command.arg("-lgcc");
        }
    }
    command.arg("-o").arg(out);
    command.args(&options.args);
    // After the objects, which is where a linker that resolves left to right
    // wants them: a library is searched for the symbols the objects before it
    // left undefined.
    for dir in &options.search {
        command.arg("-L").arg(dir);
    }
    for lib in &options.libs {
        command.arg(format!("-l{lib}"));
    }

    // Windows will not let a running program be overwritten — twig building
    // itself, say — but will let it be renamed. So an existing output is moved
    // aside first, and removed afterwards if nothing is running it any more.
    let aside = if cfg!(windows) && out.exists() {
        let mut aside = out.as_os_str().to_owned();
        aside.push(".old");
        let aside = PathBuf::from(aside);
        let _ = std::fs::remove_file(&aside);
        std::fs::rename(out, &aside).ok().map(|_| aside)
    } else {
        None
    };

    let done = command.output().map_err(|e| {
        format!(
            "cannot run the linker `{}`: {e}\nset another with `-C linker=<path>`",
            options.linker
        )
    })?;
    say(&done.stdout, &mut std::io::stdout());
    say(&done.stderr, &mut std::io::stderr());
    if let Some(aside) = aside {
        let _ = std::fs::remove_file(aside);
    }
    if !done.status.success() {
        return Err(format!("`{}` failed: {}", options.linker, done.status));
    }
    Ok(())
}

/// The path of clang's builtins library, as the linker driver reports it, or
/// `None` when it does not answer (it is not clang).
fn compiler_rt(linker: &str) -> Option<PathBuf> {
    let out = Command::new(linker)
        .args(["-rtlib=compiler-rt", "--print-libgcc-file-name"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
    path.exists().then_some(path)
}

/// Write what the linker said, **as bytes**: a linker names files, and a path
/// is not required to be UTF-8.
fn say(said: &[u8], to: &mut impl std::io::Write) {
    let _ = to.write_all(said);
    let _ = to.flush();
}
