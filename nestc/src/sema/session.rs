//! The analysis session — the library-first entry point every front end (the
//! `nestc` binary, a future LSP server, tests) drives.
//!
//! A [`Session`] owns everything a whole-program analysis touches: the
//! [`SourceMap`], one parsed [`Ast`] per loaded file, the package registry, the
//! global [`DefTable`], the [`LangItems`] registry, and the collected
//! diagnostics. Files are parsed **once** and cached; importing the same file or
//! package twice reuses the first result.
//!
//! The orchestration is a worklist: starting from an entry file, [`Session`]
//! parses and collects a file's definitions, discovers its `import`s, and
//! enqueues their targets — loading sibling files (`import "..."`) through a
//! pluggable [`FileLoader`] and packages (`import <...>`) from the registry. Once
//! the transitive set is collected, the import / resolve / desugar stages run.

use std::collections::{HashMap, HashSet};

use crate::common::diagnostic::Diagnostic;
use crate::common::options::{Options, variant_name as variant};
use crate::common::source::{FileId, FileSpan, SourceMap};
use crate::common::span::Span;
use crate::common::symbol::Symbol;
use crate::parser::ast::Ast;
use crate::parser::parse::Parser;

use super::def::{DefId, DefKind, DefTable, LangItems, Visibility};
use super::imports::ImportDecl;

/// Where to find the `core` package when nothing says otherwise.
///
/// `core` is an ordinary package — a directory of `.nest` files rooted at
/// `core.nest` — and the compiler ships *no* copy of it. This default points at
/// the one in the repository, which is what lets the test suite and a dev build
/// run straight from a checkout; a real driver overrides it (see
/// [`Session::with_core_path`]) or sets `NEST_CORE`.
pub fn default_core_path() -> String {
    if let Ok(p) = std::env::var("NEST_CORE") {
        return p;
    }
    if let Some(p) = crate::common::install::shipped("packages/core/package.nest") {
        return p.to_string_lossy().into_owned();
    }
    // `nestc/` sits next to `packages/` in the repository, which is where
    // every shipped package (`core`, and later `std`, `c`, ...) lives.
    format!(
        "{}/../packages/core/package.nest",
        env!("CARGO_MANIFEST_DIR")
    )
}

/// Where to find the `std` package when nothing says otherwise.
///
/// `std` ships **with the compiler and is versioned with it**, the way Rust's
/// does: one `std` per `nestc`, so a program never has to resolve which one it
/// is being built against. This is what that decision costs — a second default
/// path beside `core`'s.
///
/// It is a *fallback* and not a link. Registering the path only makes
/// `import <std/io>` resolvable; a program that does not write that import gets
/// nothing from here, and `-L` or `--package std=<path>` replaces it — which is
/// how `twig` will hand over a `std` it resolved itself.
pub fn default_std_path() -> String {
    if let Ok(p) = std::env::var("NEST_STD") {
        return p;
    }
    if let Some(p) = crate::common::install::shipped("packages/std/package.nest") {
        return p.to_string_lossy().into_owned();
    }
    format!(
        "{}/../packages/std/package.nest",
        env!("CARGO_MANIFEST_DIR")
    )
}

/// The fixed-name primitive types the prelude makes available without an import
/// (§4.6). They have no source definition; each becomes a [`DefKind::Primitive`]
/// def in the builtins scope.
///
/// `never` is here for its *spelling* only: it was always the type of `return`,
/// `break` and a `loop` with no `break`, and this is what lets a signature
/// promise divergence (`abort :: func () -> never`). `string` is **not** here —
/// `str` is an ordinary `distinct []u8` in `core`, found by its `#lang` tag; a
/// stale entry meant `x: string` resolved to a primitive with no `Ty`, silently
/// becoming an error type with no diagnostic.
///
/// The width-parameterized *spellings* are **not** listed here: the signed /
/// unsigned integers `i<N>` / `u<N>` (arbitrary `N` in `1..=65535`, `i1`
/// excluded, `u1` an alias of `bool`) and the floats `f16`/`f32`/`f64`/
/// `f128`. There are far too many to pre-register, so the resolver synthesizes
/// each on first use and interns it into the builtins scope (see
/// `sema::resolve`). `isize`/`usize` are the only pointer-sized integers; there
/// is no bare `int`/`uint`.
/// `int` and `uint` are the two integer **families** (§3.1): generic type
/// constructors taking one `const N: u16` width, of which every `i<N>` /
/// `u<N>` is an instance. They are fixed names rather than synthesized ones
/// because they carry no width in the name — `int.<32>` *is* `i32`, written
/// with the width as an argument instead of as spelling.
///
/// `usize` / `isize` are **not** here: they are `distinct` types declared in
/// `core/types/num.nest` over `uint.<PTR_BITS>` / `int.<PTR_BITS>`, found by `#lang`
/// tag like every other core type the compiler wires to.
/// The one file of `core` the compiler **writes** rather than reads: the build's
/// own settings (see [`Session::target_module_source`]). It is a member of
/// `core` rather than a package of its own so that it can name `core`'s `Os` /
/// `Arch` / `Profile` enums — the coupling is then between two files of one
/// package, not between the compiler and a library's vocabulary.
pub const TARGET_FILE: &str = "target.nest";

pub const PRIMITIVES: &[&str] = &["bool", "char", "int", "never", "opaque", "uint", "void"];

/// Resolves `import "spec"` file specifiers to a stable key and source text.
///
/// Injecting this is what lets the analyzer run against an in-memory file set in
/// tests (and, later, an editor's unsaved buffers) instead of only the real
/// filesystem.
pub trait FileLoader: Send {
    /// Resolve `spec` — exactly as written in `import "spec"` — relative to the
    /// importing file `from`. Returns `(key, source)` where `key` is a stable
    /// identity used for the parse-once cache, or an error message.
    fn load(&self, from: &str, spec: &str) -> Result<(String, String), String>;
}

/// The default loader: resolve the spec against the importing file's directory
/// on the real filesystem.
#[derive(Debug, Default)]
pub struct FsLoader;

impl FileLoader for FsLoader {
    fn load(&self, from: &str, spec: &str) -> Result<(String, String), String> {
        load_from_fs(from, spec)
    }
}

/// `path` with its `.` and `..` components folded away, lexically.
///
/// The path is a file's identity, so `json/../encode.nest` and `encode.nest`
/// beside it must spell one key — otherwise a file reached two ways is loaded
/// twice and every type in it is declared twice.
fn normalize(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(out.components().next_back(), Some(Component::Normal(_))) =>
            {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// The file `import "spec"` in `from` names: `spec` against `from`'s directory,
/// normalized, with `.nest` when it has no extension. Its spelling is the key
/// [`FsLoader`] loads it under, so a loader that shadows some files — an
/// editor's unsaved buffers — finds them by it.
pub fn resolve_import(from: &str, spec: &str) -> std::path::PathBuf {
    use std::path::Path;
    let base = Path::new(from).parent().unwrap_or_else(|| Path::new(""));
    let mut path = normalize(&base.join(spec));
    if path.extension().is_none() {
        path.set_extension("nest");
    }
    path
}

/// Resolve `spec` against `from`'s directory and read it. Shared by [`FsLoader`]
/// and by [`MemLoader`]'s fallback.
fn load_from_fs(from: &str, spec: &str) -> Result<(String, String), String> {
    let path = resolve_import(from, spec);
    let key = slashed(path.to_string_lossy().into_owned());
    match std::fs::read_to_string(&path) {
        Ok(src) => Ok((key, src)),
        Err(err) => Err(format!("cannot read import \"{spec}\": {err}")),
    }
}

/// An in-memory loader for tests: `import "spec"` looks `spec` up in a map,
/// after normalizing away a leading `./` and a `.nest` suffix, and falls back to
/// the real filesystem when the map has no entry.
///
/// The fallback is what lets an in-memory program import the on-disk `core`: the
/// overlay-then-disk shape is also what an editor needs, where unsaved buffers
/// shadow the files behind them.
#[derive(Debug, Default)]
pub struct MemLoader {
    files: HashMap<String, String>,
}

impl MemLoader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, name: &str, src: &str) -> Self {
        self.files.insert(Self::norm(name), src.to_string());
        self
    }

    fn norm(spec: &str) -> String {
        spec.trim_start_matches("./")
            .trim_end_matches(".nest")
            .to_string()
    }
}

impl FileLoader for MemLoader {
    fn load(&self, from: &str, spec: &str) -> Result<(String, String), String> {
        let key = Self::norm(spec);
        if let Some(src) = self.files.get(&key) {
            return Ok((format!("mem:{key}"), src.clone()));
        }
        load_from_fs(from, spec)
            .map_err(|err| format!("no in-memory file for import \"{spec}\", and {err}"))
    }
}

/// A registered package: its name and the path of its root namespace file.
/// `<std>` evaluates to that root; `<std/io>` walks into its public member `io`.
///
/// The path goes through the session's [`FileLoader`], so a package's own files
/// import each other exactly the way user files do — there is no package-internal
/// import mechanism, because a package is just a directory.
#[derive(Debug, Clone)]
pub struct Package {
    pub name: String,
    pub root_path: String,
    /// Whether something *said* where this package is, as opposed to the
    /// compiled-in default for `core`.
    ///
    /// It is the difference between a fact and a fallback. A `-L` directory
    /// holding a `core/` is a person pointing at the `core` they mean, and it
    /// has to beat the path this binary was built with — otherwise a compiler
    /// built from a checkout would keep compiling against that checkout
    /// wherever it was run. An **explicit** registration is the opposite: a
    /// build tool that resolved a package to a path has already done the
    /// searching, and a directory on the command line must not silently
    /// substitute a different copy.
    pub explicit: bool,
}

/// Per-file analysis bookkeeping, created when a file is collected. The parsed
/// [`Ast`] itself lives in [`Session::asts`] (populated earlier, at parse time).
pub struct FileMeta {
    /// The namespace def representing this whole file (§4: a file *is* an
    /// anonymous namespace).
    pub ns: DefId,
    /// Import declarations found in the file, wired up by the imports stage.
    pub imports: Vec<ImportDecl>,
    /// Display name / path, mirrored from the [`SourceMap`] for convenience.
    pub name: String,
}

/// The whole-compilation analysis database.
/// One `@test` the entry point of a test binary will run.
#[derive(Debug, Clone)]
pub struct TestCase {
    /// The canonical path it is reported under — `math.adds`, which is what the
    /// compiler knows the function by and what a filter would have to match.
    pub name: String,
    pub def: DefId,
    /// The `#lang("test_result")` instantiation that runs it, when it returns a
    /// `Result`: the wrapper that turns an `.err` into a failure saying what the
    /// error was. `None` for a `void` test, which needs no wrapper, and for a
    /// `core` that claims no such item.
    pub wrapper: Option<DefId>,
}

pub struct Session {
    pub sources: SourceMap,
    pub defs: DefTable,
    pub lang_items: LangItems,
    pub diagnostics: Vec<Diagnostic>,
    /// Parsed syntax trees, keyed by [`FileId`] (populated at parse time).
    pub asts: HashMap<FileId, Ast>,
    /// Per-file analysis metadata, keyed by [`FileId`] (populated at collection).
    pub files: HashMap<FileId, FileMeta>,
    /// What each definition declares, keyed by [`DefId`]: recorded here by
    /// [`super::decl::record`] for this compilation's own files, and read out of
    /// its metadata for each library's (`crate::library`).
    ///
    /// It is the library's answer to a question that would otherwise need the
    /// declaring file's syntax tree — which a package compiled against another
    /// does not have.
    pub decls: super::decl::DeclTable,
    /// The lowered IR of each file, keyed by [`FileId`] (populated by the lower
    /// stage after inference).
    pub ir: HashMap<FileId, crate::ir::Program>,
    /// The IR's id allocator and per-node side table (spans above all), shared
    /// by every lowered file.
    ///
    /// It sits on the session rather than on each
    /// [`Program`](crate::ir::Program) because [`IrId`](crate::ir::IrId)s are
    /// unique across the whole compilation: lowering is per file, but every pass
    /// after it is whole-program and must be able to ask for a node's span
    /// without first working out which file the node came from.
    pub ir_meta: crate::ir::Meta,
    /// Every lowered function in the compilation, merged out of [`Session::ir`]
    /// once lowering is done. This is what the whole-program passes — validation,
    /// monomorphization, LIR lowering — read; the per-file programs above stay
    /// as the record of what lowering produced for each file on its own.
    pub linked: crate::ir::Linked,
    /// The whole-program `impl` index, and each impl's target resolved into
    /// types.
    ///
    /// Inference builds and borrows the table, then drops it; monomorphization
    /// needs the same answers long afterwards — a `Dispatch::Generic` call is a
    /// bound with no impl chosen, and choosing one is exactly a search over
    /// this. The two travel together because the second is indexed by the
    /// first: `impl_targets[i]` is the resolved target of `impls.impls[i]`.
    pub impls: super::impls::ImplTable,
    pub impl_targets: Vec<super::infer::ImplTarget>,
    /// Everything this build decided for the compiler — the target, and the
    /// run-time behaviours a profile chooses (§ [`Options`]).
    ///
    /// Public and plainly assignable: the driver fills it from `-C` pairs, a
    /// test assigns it directly, and every stage that cares reads it from here
    /// rather than assuming an answer of its own.
    pub options: Options,
    /// The synthetic builtins namespace (primitives) that backs the prelude.
    pub builtins: DefId,
    /// Namespaces globbed into every file's outermost scope (the prelude:
    /// builtins + the public members of `core`).
    pub prelude_globs: Vec<DefId>,
    /// Registered packages, by name.
    packages: HashMap<String, Package>,
    /// Directories searched for a package that nothing registered (`-L`).
    ///
    /// A package `foo` is `<dir>/foo/foo.nest` — the layout `packages/` in this
    /// repository already has, and the one a package tool would unpack into.
    /// Searched in the order given, so the first `-L` wins, which is what a
    /// person overriding one library with a local build expects.
    search_paths: Vec<String>,
    /// Which loaded files are package roots, and under what package name — used
    /// to give a package's members a `pkg.member` canonical path.
    pub pkg_of: HashMap<FileId, String>,
    /// Each loaded package's directory, by name: what a file's path inside the
    /// package — and so its canonical path — is measured from.
    pkg_dir: HashMap<String, String>,
    /// Packages read in from a library's metadata rather than compiled here, in
    /// the order they were read (`crate::library`).
    pub libraries: Vec<crate::library::Loaded>,
    /// A loaded library keeps the collector's books (`-C gc=precise`) though
    /// this build does not: the program then still defines the shadow-stack
    /// head and the write barrier it calls (`crate::library::read`).
    pub precise_libraries: bool,
    /// The first IR id this session's own lowering allocated: every id below it
    /// belongs to a library.
    pub own_ir_base: u32,
    /// How many IR ids there were when monomorphization started. A library's
    /// metadata carries the facts on ids below this and not the ones
    /// monomorphization's copies are stamped with, which it rebuilds.
    pub ir_before_mono: u32,
    /// How many defs there were then: the ones after it are monomorphization's
    /// instances, which a library's metadata leaves out for the same reason.
    pub defs_before_mono: u32,
    /// For each `Result`-returning `@test`, the `#lang("test_result")`
    /// instantiation that runs it: the one thing in a test build that no source
    /// names, so monomorphization has to be asked for it (`crate::sema::tests`
    /// of this module, and `lir::entry`).
    ///
    /// Empty in every build that is not `--test`, and empty in one whose `core`
    /// claims no such item.
    pub test_wrappers: HashMap<DefId, DefId>,
    /// The entry file's directory, when the entry is not a package's root: what
    /// the canonical path of a file outside every package is measured from
    /// ([`Session::program_module_path`]).
    entry_dir: Option<(FileId, String)>,
    /// The directory the **entry package's** own files live under, whether that
    /// is a package's directory or a program's entry directory.
    ///
    /// It is what `--test` is measured against: a test binary runs the tests of
    /// the package being compiled and not of everything it imports, and "the
    /// package being compiled" is a question only this file can answer — a def
    /// knows its file, and a file knows its path, and nothing in between records
    /// which package a non-root file belongs to.
    entry_base: Option<String>,
    /// Module paths already reported as claimed by both a file and a directory
    /// (see [`Session::module_twin`]), so the pair is reported once.
    pub(crate) twins_reported: HashSet<Vec<Symbol>>,
    /// Cache: source key → the [`FileId`] it was parsed into (parse-once).
    cache: HashMap<String, FileId>,
    loader: Box<dyn FileLoader>,
}

impl Session {
    /// The text of `def`'s `@doc` — its `///` comment — when it has one.
    ///
    /// Read off the def, where resolution recorded the attribute's value, so it
    /// answers for a declaration in a compiled library as well as in source.
    pub fn doc_of(&self, def: DefId) -> Option<String> {
        let doc = self.defs.resolve_alias(self.lang_items.get("doc")?);
        self.defs
            .get(def)
            .attrs
            .iter()
            .find(|a| self.defs.resolve_alias(a.def) == doc)
            .and_then(|a| match a.args.first() {
                Some((_, crate::ir::const_eval::ConstValue::Str(s))) => Some(s.clone()),
                _ => None,
            })
    }

    /// A session using the real filesystem loader, with `core` at
    /// [`default_core_path`].
    pub fn new() -> Self {
        Self::with_loader(Box::new(FsLoader))
    }

    /// A session with a custom [`FileLoader`] (e.g. [`MemLoader`] for tests).
    pub fn with_loader(loader: Box<dyn FileLoader>) -> Self {
        Self::with_loader_and_core(loader, &default_core_path())
    }

    /// A session whose `core` package root is `core_path`. The path is resolved
    /// by the session's loader, so an in-memory `core` is as valid as an on-disk
    /// one.
    pub fn with_core_path(core_path: &str) -> Self {
        Self::with_loader_and_core(Box::new(FsLoader), core_path)
    }

    fn with_loader_and_core(loader: Box<dyn FileLoader>, core_path: &str) -> Self {
        let mut defs = DefTable::new();
        // The builtins namespace holds the primitive types.
        let builtins = defs.alloc(
            Symbol::new("<builtins>"),
            DefKind::Namespace,
            Visibility::Public,
            None,
            None,
            None,
            None,
            Vec::new(),
        );
        for prim in PRIMITIVES {
            let id = defs.alloc(
                Symbol::new(prim),
                DefKind::Primitive,
                Visibility::Public,
                Some(builtins),
                None,
                None,
                None,
                vec![Symbol::new(prim)],
            );
            defs.get_mut(builtins)
                .ns
                .members
                .insert(Symbol::new(prim), id);
        }
        let mut session = Self {
            sources: SourceMap::new(),
            defs,
            lang_items: LangItems::new(),
            diagnostics: Vec::new(),
            asts: HashMap::new(),
            files: HashMap::new(),
            decls: super::decl::DeclTable::new(),
            ir: HashMap::new(),
            ir_meta: crate::ir::Meta::new(),
            linked: crate::ir::Linked::default(),
            impls: super::impls::ImplTable::default(),
            impl_targets: Vec::new(),
            options: Options::default(),
            builtins,
            prelude_globs: vec![builtins],
            packages: HashMap::new(),
            search_paths: Vec::new(),
            pkg_of: HashMap::new(),
            pkg_dir: HashMap::new(),
            entry_dir: None,
            entry_base: None,
            libraries: Vec::new(),
            precise_libraries: false,
            own_ir_base: 0,
            ir_before_mono: 0,
            defs_before_mono: 0,
            test_wrappers: HashMap::new(),
            twins_reported: HashSet::new(),
            cache: HashMap::new(),
            loader,
        };
        // `core` starts on the compiled-in path, as a **fallback**: a `-L`
        // directory with a `core/` in it replaces this, and an explicit
        // registration always does.
        session.packages.insert(
            "core".to_string(),
            Package {
                name: "core".to_string(),
                root_path: core_path.to_string(),
                explicit: false,
            },
        );
        // `std` the same way, and for the same reason it is a *fallback*: it
        // ships with this compiler, so `import <std/io>` resolves out of the
        // box, and a `-L` directory or a `--package std=` replaces it. Unlike
        // `core` it is not globbed into anything — nothing reaches it without
        // an import naming it.
        session.packages.insert(
            "std".to_string(),
            Package {
                name: "std".to_string(),
                root_path: default_std_path(),
                explicit: false,
            },
        );
        session
    }

    /// Register a package by name and root *path*. Call before [`Session::analyze`]
    /// to make `import <name/...>` resolvable; the package manager passes the set
    /// of linked libraries this way. `core` is registered automatically.
    pub fn register_package(&mut self, name: &str, root_path: &str) {
        self.packages.insert(
            name.to_string(),
            Package {
                name: name.to_string(),
                root_path: root_path.to_string(),
                explicit: true,
            },
        );
    }

    /// The directory package `name`'s root file is in, when it is known.
    pub fn package_dir(&self, name: &str) -> Option<&std::path::Path> {
        std::path::Path::new(&self.packages.get(name)?.root_path).parent()
    }

    /// Add a directory to search for packages nothing registered (`-L`).
    ///
    /// Call before analysis: a package is found the first time it is imported,
    /// and a path added afterwards is a path that arrives too late to matter.
    pub fn add_search_path(&mut self, dir: &str) {
        self.search_paths.push(dir.to_string());
    }

    /// Where `name`'s root file is, by the rules a `-L` directory sets up.
    ///
    /// A package is a **directory named after itself** holding a root file of
    /// the same name: `foo` is `<dir>/foo/foo.nest`. One convention, checked on
    /// the filesystem rather than guessed at, so that "unknown package" means
    /// the directories were searched and it was not in any of them.
    fn search_for_package(&self, name: &str) -> Option<String> {
        use std::path::Path;
        self.search_paths.iter().find_map(|dir| {
            let root = Path::new(dir).join(name).join("package.nest");
            root.exists().then(|| root.to_string_lossy().into_owned())
        })
    }

    /// The package `name` resolves to: an explicit registration, then the search
    /// paths, then a non-explicit default.
    fn package(&self, name: &str) -> Option<Package> {
        match self.packages.get(name) {
            Some(p) if p.explicit => Some(p.clone()),
            registered => self
                .search_for_package(name)
                .map(|root_path| Package {
                    name: name.to_string(),
                    root_path,
                    explicit: false,
                })
                .or_else(|| registered.cloned()),
        }
    }

    // ===< Parse-once loading >===

    /// Parse `src` named `name` into a fresh file, or return the cached
    /// [`FileId`] if `key` was already loaded. Parse errors are folded into the
    /// session diagnostics. Does not collect defs — the caller drives that.
    fn parse_cached(&mut self, key: &str, name: &str, src: &str) -> FileId {
        if let Some(&id) = self.cache.get(key) {
            return id;
        }
        let file = self.sources.add(name.to_string(), src.to_string());
        let (ast, errors) = Parser::parse_file(src, file);
        for err in errors {
            self.diagnostics
                .push(crate::common::diagnostic::simple_error(
                    file,
                    err.span,
                    err.message,
                ));
        }
        self.asts.insert(file, ast);
        self.cache.insert(key.to_string(), file);
        file
    }

    /// `std`'s runtime file (`std/rt`), loaded on its own: what answers the
    /// `#lang` hooks `core` declares for a program that imports nothing from
    /// `std`. Only the root is parsed besides it, for the package's directory,
    /// and only what the runtime itself imports is read.
    pub fn load_std_runtime(&mut self) -> Option<FileId> {
        let root = self.load_package("std")?;
        let name = self.sources.file(root)?.name.clone();
        let at = FileSpan::new(root, Span::new(0, 0));
        let file = self.load_file(&name, "rt/rt.nest", at)?;
        self.pkg_of.entry(file).or_insert_with(|| "std".to_string());
        Some(file)
    }

    /// Load a package's root namespace, returning its file. Reports an error and
    /// returns `None` for an unregistered package.
    pub fn load_package(&mut self, name: &str) -> Option<FileId> {
        let key = format!("pkg:{name}");
        if let Some(&id) = self.cache.get(&key) {
            return Some(id);
        }
        let pkg = self.package(name)?;
        // The root is loaded through the loader so that the *file name* it is
        // parsed under is its real path: that name is what a relative
        // `import "sibling.nest"` inside the package resolves against.
        let (path, src) = match self.loader.load("", &pkg.root_path) {
            Ok(pair) => pair,
            Err(msg) => {
                self.diagnostics.push(Diagnostic::error(format!(
                    "cannot load package `{name}`: {msg}"
                )));
                return None;
            }
        };
        let file = self.parse_cached(&key, &path, &src);
        self.pkg_of.insert(file, pkg.name.clone());
        if let Some(dir) = parent_of(&path) {
            self.pkg_dir.insert(pkg.name.clone(), dir.to_string());
        }
        Some(file)
    }

    /// Where a file of package `pkg` sits inside it, as namespace segments —
    /// the part of its canonical path after the package's own name.
    ///
    /// Every file is a namespace of its own, the way a Rust module is, so the
    /// path is the file's: `std/serialize/json/writer.nest` is
    /// `std.serialize.json.writer`. The root `package.nest` is the package
    /// itself, and a directory's file of the same name (`serialize/serialize.nest`)
    /// is the directory, so neither adds a segment.
    pub fn module_path(&self, pkg: &str, file_name: &str) -> Vec<Symbol> {
        let Some(rel) = self
            .pkg_dir
            .get(pkg)
            .and_then(|dir| file_name.strip_prefix(dir.as_str()))
            .map(|r| r.trim_start_matches('/'))
        else {
            return Vec::new();
        };
        let mut segments: Vec<&str> = rel.split('/').collect();
        if let Some(last) = segments.pop() {
            let stem = last.strip_suffix(".nest").unwrap_or(last);
            let is_dir_root = segments.last() == Some(&stem);
            if !(segments.is_empty() && stem == "package") && !is_dir_root {
                segments.push(stem);
            }
        }
        segments.into_iter().map(Symbol::new).collect()
    }

    /// Where a file outside every package sits in the program, as namespace
    /// segments: its path from the entry file's directory, by the rules
    /// [`Session::module_path`] uses inside a package, with the entry itself as
    /// the root.
    ///
    /// Without it every such file had an empty path, and so did every
    /// declaration in it: a `message` in one file and a `message` in another
    /// were one symbol, and one silently replaced the other. A file that is not
    /// under the entry's directory keeps its whole path, which is still its own.
    pub fn program_module_path(&self, file: FileId, file_name: &str) -> Vec<Symbol> {
        let Some((entry, dir)) = &self.entry_dir else {
            return Vec::new();
        };
        if *entry == file {
            return Vec::new();
        }
        let rel = match file_name.strip_prefix(dir.as_str()) {
            Some(rel) if dir.is_empty() || dir.ends_with(':') || rel.starts_with('/') => {
                rel.trim_start_matches('/')
            }
            _ => file_name.trim_start_matches('/'),
        };
        let mut segments: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        if let Some(last) = segments.pop() {
            let stem = last.strip_suffix(".nest").unwrap_or(last);
            if segments.last() != Some(&stem) {
                segments.push(stem);
            }
        }
        segments.into_iter().map(Symbol::new).collect()
    }

    /// Settle what the entry file is, before anything is loaded.
    ///
    /// **An entry that is a registered package's root is that package.** It is
    /// how a package is compiled on its own — `nestc std/package.nest --package
    /// std=std/package.nest` — and without it the entry was a nameless program
    /// whose `import <std/...>` loaded the same files a second time, as a second
    /// set of types. Any other entry is the root of a program, and the files it
    /// reaches outside every package are named from its directory.
    pub fn claim_entry(&mut self, file: FileId) {
        let Some(name) = self.sources.file(file).map(|f| f.name.clone()) else {
            return;
        };
        let owner = self
            .packages
            .values()
            .find(|p| same_file(&p.root_path, &name))
            .map(|p| p.name.clone());
        match owner {
            Some(pkg) => {
                self.cache.insert(format!("pkg:{pkg}"), file);
                self.pkg_of.insert(file, pkg.clone());
                let dir = parent_of(&name).unwrap_or("");
                self.pkg_dir.insert(pkg, normalize_str(dir));
                self.entry_base = Some(normalize_str(dir));
            }
            None => {
                // An in-memory name has no directory, only its loader's `mem:`
                // prefix, which every file it loads shares.
                let dir = match (parent_of(&name), name.find(':')) {
                    (Some(dir), _) => normalize_str(dir),
                    (None, Some(colon)) => name[..=colon].to_string(),
                    (None, None) => String::new(),
                };
                self.entry_base = Some(dir.clone());
                self.entry_dir = Some((file, dir));
            }
        }
    }

    /// The other file that would be the same module as `file_name`, when it
    /// exists: `x.nest` for `x/x.nest`, and `x/x.nest` for `x.nest`.
    ///
    /// Both are the namespace `pkg.x` ([`Session::module_path`]), and a
    /// declaration's canonical path is its namespace's — so were both compiled,
    /// an `Error` in each would be one type with one symbol, whichever file
    /// imported which. A package may therefore have one or the other, the way a
    /// Rust crate may have `x.rs` or `x/mod.rs`, and having both is an error
    /// wherever either is loaded.
    pub fn module_twin(&self, pkg: &str, file_name: &str) -> Option<String> {
        let dir = self.pkg_dir.get(pkg)?;
        let rel = file_name
            .strip_prefix(dir.as_str())?
            .trim_start_matches('/');
        let stem = rel.strip_suffix(".nest")?;
        let (parent, last) = match stem.rfind('/') {
            Some(i) => (&stem[..i], &stem[i + 1..]),
            None => ("", stem),
        };
        if parent.is_empty() && last == "package" {
            return None;
        }
        let parent_last = parent.rsplit('/').next().unwrap_or("");
        let twin = if !parent.is_empty() && parent_last == last {
            // `a/x/x.nest` → `a/x.nest`
            format!("{dir}/{parent}.nest")
        } else if parent.is_empty() {
            format!("{dir}/{last}/{last}.nest")
        } else {
            format!("{dir}/{parent}/{last}/{last}.nest")
        };
        std::path::Path::new(&twin).is_file().then_some(twin)
    }

    /// Whether `from` is a file of the `core` package, so a `target.nest` beside
    /// it is *the* generated one rather than some other package's file of the
    /// same name.
    ///
    /// `spec` is the import as written, so a file in one of `core`'s folders
    /// reaches it as `"../target.nest"`: what matters is that it lands in the
    /// package's root directory.
    fn core_target_dir(&self, from: &str, spec: &str) -> Option<String> {
        // Through `package`, not the map: a `-L` core has a different parent
        // directory from the compiled-in one, and it is the one being read.
        //
        // Compared as paths, not strings: on Windows the two may spell the
        // separator differently and still name one directory.
        let core = self.package("core")?;
        let root = normalize(std::path::Path::new(&core.root_path));
        let root_dir = root.parent()?;
        let from_dir = std::path::Path::new(from).parent()?;
        let at = normalize(&from_dir.join(spec));
        let named = at.file_name().and_then(|n| n.to_str()) == Some(TARGET_FILE);
        let dir = at.parent()?;
        (named && dir == root_dir).then(|| dir.to_string_lossy().into_owned())
    }

    /// The source of the generated `target` file.
    ///
    /// Everything the build decided that a *program* may reasonably ask about,
    /// as ordinary public constants. It is a real Nest file, parsed and checked
    /// like any other, because that is what keeps it honest: `PTR_BITS` is a
    /// `u16` constant here for the same reason an integer width is a `u16`
    /// everywhere else (§3.1), and `core` reads it with an ordinary import.
    ///
    /// `PTR_BITS` in particular is what lets `usize` be *defined* rather than
    /// built in — `usize :: distinct uint.<PTR_BITS>` in `core` — so the one
    /// target-dependent number in the type system enters through a declaration a
    /// reader can look at.
    pub(crate) fn target_module_source(&self) -> String {
        let o = &self.options;
        format!(
            "// Generated by the compiler. Describes the build in progress; the\n\
             // types it names are declared in `os.nest` beside it.\n\
             {{ Os, Arch, Profile }} :: import \"os.nest\"\n\
             \n\
             @public PTR_BITS: u16 :: {bits}\n\
             @public OS: Os :: .{os}\n\
             @public ARCH: Arch :: .{arch}\n\
             @public PROFILE: Profile :: .{profile}\n\
             \n\
             // The C types whose width or signedness the target decides, and\n\
             // `void`, which does not vary at all. `core/c` names them; they are\n\
             // here because this is the file that knows what the build is, and\n\
             // because `c.nest` cannot spell them itself — it declares `int`,\n\
             // which shadows the family there, and `void`, which would name\n\
             // itself.\n\
             @public C_LONG  :: {clong}\n\
             @public C_ULONG :: {culong}\n\
             @public C_CHAR  :: {cchar}\n\
             @public C_VOID  :: void\n",
            bits = o.target.pointer_bits,
            os = variant(o.target.os),
            arch = variant(o.target.arch),
            profile = variant(o.profile),
            clong = format!("i{}", c_long_bits(&o.target)),
            culong = format!("u{}", c_long_bits(&o.target)),
            cchar = if c_char_signed(&o.target) { "i8" } else { "u8" },
        )
    }

    /// Resolve and load a sibling file spec relative to `from`. Reports the
    /// loader error (pinned at `span`) and returns `None` on failure.
    pub fn load_file(&mut self, from: &str, spec: &str, at: FileSpan) -> Option<FileId> {
        // `core`'s `target.nest` is generated, not read: it describes the build,
        // which lives in `Options` and not on disk. It is intercepted here, at
        // the sibling-import hop, so that everything else about it is ordinary —
        // it parses, collects, resolves and type-checks like any core file.
        if let Some(dir) = self.core_target_dir(from, spec) {
            let key = format!("gen:{TARGET_FILE}");
            let src = self.target_module_source();
            // Named with `core`'s real directory, not a placeholder: the file's
            // name is what its own relative imports resolve against, and it
            // imports `os.nest` beside it.
            let name = format!("{dir}/{TARGET_FILE}");
            let file = self.parse_cached(&key, &name, &src);
            self.pkg_of.insert(file, "core".to_string());
            return Some(file);
        }
        match self.loader.load(from, spec) {
            Ok((key, src)) => Some(self.parse_cached(&key, &key, &src)),
            Err(msg) => {
                self.diagnostics
                    .push(Diagnostic::error(msg).with_primary(at, ""));
                None
            }
        }
    }

    /// Load the entry file through the loader (no importer). Handy for tests and
    /// for a driver that wants the [`MemLoader`] / [`FsLoader`] to own the entry
    /// too, rather than adding it to the [`SourceMap`] by hand.
    pub fn load_entry(&mut self, spec: &str) -> Option<FileId> {
        match self.loader.load("", spec) {
            Ok((key, src)) => Some(self.parse_cached(&key, &key, &src)),
            Err(msg) => {
                self.diagnostics.push(Diagnostic::error(msg));
                None
            }
        }
    }

    /// Whether a file has already been collected (has a [`FileMeta`]).
    /// Make `root`, a file read from a library, what `import <name>` loads.
    pub fn adopt_library_root(&mut self, name: &str, root: FileId) {
        self.cache.insert(format!("pkg:{name}"), root);
    }

    /// The library `file` was read in from, if it was.
    pub fn library_of_file(&self, file: FileId) -> Option<&crate::library::Loaded> {
        self.libraries.iter().find(|l| l.owns_file(file))
    }

    /// Whether `file` came from a library, and so was analyzed where the library
    /// was compiled rather than here.
    pub fn is_foreign_file(&self, file: FileId) -> bool {
        self.library_of_file(file).is_some()
    }

    /// Whether `def` came from a library.
    pub fn is_foreign_def(&self, def: DefId) -> bool {
        self.libraries.iter().any(|l| l.owns_def(def))
    }

    /// Whether `file` belongs to the package being compiled, rather than to one
    /// it imports.
    ///
    /// A path prefix, because that is what a package *is* — a directory
    /// ([`Session::load_package`]) — and because the alternative, a map filled
    /// in as files are loaded, would have to agree with the prefix rule anyway
    /// to name them.
    pub fn in_entry_package(&self, file: FileId) -> bool {
        let Some(base) = &self.entry_base else {
            return false;
        };
        self.sources
            .file(file)
            .is_some_and(|f| f.name.starts_with(base.as_str()))
    }

    /// Every `@test` function of the package being compiled, in source order.
    pub fn entry_package_tests(&self) -> Vec<TestCase> {
        self.linked
            .funcs()
            .filter(|f| crate::ir::check::declarations::is_test(&self.defs, f.def))
            .filter(|f| !self.is_foreign_def(f.def))
            .filter(|f| {
                self.linked
                    .file_of(f.def)
                    .is_some_and(|file| self.in_entry_package(file))
            })
            .map(|f| TestCase {
                name: self.defs.canonical_string(f.def),
                def: f.def,
                wrapper: self.test_wrappers.get(&f.def).copied(),
            })
            .collect()
    }

    pub fn is_collected(&self, file: FileId) -> bool {
        self.files.contains_key(&file)
    }

    // ===< Diagnostics helpers >===

    pub fn error(&mut self, file: FileId, span: Span, message: impl Into<String>) {
        self.diagnostics
            .push(crate::common::diagnostic::simple_error(file, span, message));
    }

    /// Whether any error-severity diagnostic was recorded.
    pub fn has_errors(&self) -> bool {
        use crate::common::diagnostic::Severity;
        self.diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

/// The directory part of a path key, or `None` if it has no separator.
/// `path`, normalized the way the loader names what it loads.
fn normalize_str(path: &str) -> String {
    slashed(
        normalize(std::path::Path::new(path))
            .to_string_lossy()
            .into_owned(),
    )
}

/// A path with `/` between its components, whatever the platform wrote.
///
/// A file's name is its identity here, and the namespace path and the symbols
/// of everything in it are cut out of that name at `/` ([`Session::module_path`]).
/// Windows accepts `/` as well as `\`, so spelling every name one way keeps a
/// file reached by two spellings one file, and keeps `\` out of symbol names.
fn slashed(path: String) -> String {
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path
    }
}

/// Whether two paths name one file: the same file on disk when both are there,
/// the same normalized spelling otherwise (an in-memory loader's names).
fn same_file(a: &str, b: &str) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => normalize_str(a) == normalize_str(b),
    }
}

fn parent_of(path: &str) -> Option<&str> {
    let separator: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    path.rfind(separator).map(|i| &path[..i])
}

/// The width of a C `long`, in bits.
///
/// Two data models are in play and the split is by operating system, not by
/// architecture: Windows is LLP64, where a `long` stays 32 bits however wide a
/// pointer is, and everything else here is LP64 (or ILP32), where a `long` is
/// exactly a pointer wide.
fn c_long_bits(target: &crate::common::options::Target) -> u32 {
    match target.os {
        "windows" => 32,
        _ => target.pointer_bits,
    }
}

/// Whether a C `char` is signed.
///
/// A plain `char` is a third type distinct from `signed char` and `unsigned
/// char`, and which one it matches is the ABI's choice. It is signed on x86 and
/// on Apple's and Microsoft's ARM64, and unsigned on the ARM and RISC-V
/// psABIs — which is the rule below, and the reason `c.char` is generated
/// rather than written down once in `c.nest`.
fn c_char_signed(target: &crate::common::options::Target) -> bool {
    match target.arch {
        "aarch64" | "riscv64" => matches!(target.os, "macos" | "windows"),
        _ => true,
    }
}
