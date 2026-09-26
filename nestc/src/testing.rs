//! What the compiler's own tests share: `core`, compiled once.
//!
//! Every test builds a session of its own, and every session needs `core` — and
//! analyzing `core` from source is most of what a small test costs. So a test
//! session reads `core` the way a build does, as a library: analyzed once per
//! test process for each set of options a test asks for (`core` describes the
//! target it was built for, and a `--test` build keeps its tests), and loaded
//! from memory into every session after that.
//!
//! A test about `core` itself — a fake one, or its own sources — builds its
//! session without this, and reads `core` from source as before.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use crate::common::options::Options;
use crate::sema::session::Session;

/// `core`'s metadata and IR, as `library::write::members` produces them.
type Built = Arc<(Vec<u8>, Vec<u8>)>;

static CORE: OnceLock<Mutex<HashMap<String, Built>>> = OnceLock::new();

/// Load `core`, compiled with `session`'s options, into `session`. Call it
/// before the entry is read, as a build reads its libraries first.
pub fn with_core(session: &mut Session) {
    let key = format!("{:?}", session.options);
    let built = {
        let mut cache = CORE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache
            .entry(key)
            .or_insert_with(|| build(session.options))
            .clone()
    };
    crate::library::read::load(session, &built.0, &built.1, Path::new("core.nlib"), true)
        .unwrap_or_else(|e| panic!("the cached `core` does not load: {e}"));
}

/// `core`, analyzed from source with `options`, as a library.
fn build(mut options: Options) -> Built {
    options.library = true;
    options.std_runtime = false;
    let mut session = Session::new();
    session.options = options;
    let root = crate::sema::session::default_core_path();
    let file = session.load_entry(&root).expect("`core`'s root loads");
    crate::sema::analyze(&mut session, file);
    assert!(!session.has_errors(), "`core`: {:#?}", session.diagnostics);
    let (meta, ir) = crate::library::write::members(&session, "core", file)
        .unwrap_or_else(|e| panic!("`core` does not write as a library: {e}"));
    Arc::new((meta, ir))
}
