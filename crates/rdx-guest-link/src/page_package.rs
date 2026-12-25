//! The page package: the WebAssembly module and its script that wasm-bindgen generates for the
//! guest page, which a splice reads from its `--assets` directory at start. The page's own
//! scripts and HTML are compiled into the splice, so a package from another build can lack what
//! they import, and a browser then refuses to link the page and shows the guest a black page. A
//! splice therefore checks the package against the page it serves before it serves either.
//!
//! A relay build is compiled with `RDX_RELAY_BUILD_ID` and its package carries the same id in a
//! file named `build-id`, which is never served; a build without the id checks no id. Only
//! `check_page_package` holds a package to the id. A splice starts on a package the page runs on
//! whatever its id, because a splice that does not start stops every guest it carries, app guests
//! and Web Connect included, not only the page.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, io,
    path::{Path, PathBuf},
};

use rdx_words::guest as words;

pub(crate) const JAVASCRIPT: &str = "text/javascript; charset=utf-8";
const WEBASSEMBLY: &str = "application/wasm";
/// Where the page package's files are served under a version, as the page imports them.
pub(crate) const PACKAGE_DIR: &str = "pkg/";
/// What the HTML entry has in front of each address it loads, until the splice knows the
/// version to put there.
pub(crate) const VERSION_PLACEHOLDER: &str = "{{v}}";
/// How the page's scripts name a package file: relative to their own versioned directory.
const SCRIPT_PACKAGE_PREFIX: &str = "./pkg/";
const BUILD_ID_FILE: &str = "build-id";
/// A servable file of the package: its name, its type and its bytes.
pub(crate) type PackageFile = (String, &'static str, Vec<u8>);
/// The export name a default import binds.
const DEFAULT: &str = "default";

/// The relay build id this splice was compiled with, if any.
pub fn built_in_relay_build_id() -> Option<&'static str> {
    option_env!("RDX_RELAY_BUILD_ID")
}

/// Why a page package is not one the guest page this splice serves can run on.
#[derive(Debug)]
pub enum PackageError {
    Unreadable {
        dir: PathBuf,
        cause: io::Error,
    },
    /// A file the page loads is not in the package, or not one the splice serves.
    Missing {
        dir: PathBuf,
        file: String,
    },
    /// A package script lacks names the page imports from it, sorted.
    Exports {
        dir: PathBuf,
        file: String,
        names: Vec<String>,
    },
    /// The package's build id is not this splice's; `found` is `None` without a `build-id` file.
    BuildId {
        dir: PathBuf,
        expected: String,
        found: Option<String>,
    },
}

impl fmt::Display for PackageError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sentence = match self {
            Self::Unreadable { dir, cause } => {
                words::splice_package_unreadable(&dir.display().to_string(), &cause.to_string())
            }
            Self::Missing { dir, file } => {
                words::splice_package_missing(&dir.display().to_string(), file)
            }
            Self::Exports { dir, file, names } => {
                words::splice_package_exports(&dir.display().to_string(), file, names)
            }
            Self::BuildId {
                dir,
                expected,
                found,
            } => words::splice_package_build_id(
                &dir.display().to_string(),
                expected,
                found.as_deref(),
            ),
        };
        out.write_str(&sentence)
    }
}

impl std::error::Error for PackageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unreadable { cause, .. } => Some(cause),
            _ => None,
        }
    }
}

/// Checks the package in `dir` against the page this splice serves, as a splice does at start,
/// and, for a relay build, against its build id.
pub fn check_page_package(dir: &Path) -> Result<(), PackageError> {
    load(dir)?;
    let Some(expected) = built_in_relay_build_id() else {
        return Ok(());
    };
    let found = match std::fs::read(dir.join(BUILD_ID_FILE)) {
        Ok(id) => Some(id),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(cause) => {
            return Err(PackageError::Unreadable {
                dir: dir.to_owned(),
                cause,
            })
        }
    };
    check_build_id(dir, found.as_deref(), expected)
}

/// The page package's servable files in `dir` with their names and types, once they are checked
/// against the page this splice serves.
pub(crate) fn load(dir: &Path) -> Result<Vec<PackageFile>, PackageError> {
    let package = read_package(dir).map_err(|cause| PackageError::Unreadable {
        dir: dir.to_owned(),
        cause,
    })?;
    let files: BTreeMap<String, Vec<u8>> = package
        .iter()
        .map(|(name, _, body)| (name.clone(), body.clone()))
        .collect();
    check(dir, &crate::splice::SCRIPTS, crate::splice::PAGE, &files)?;
    Ok(package)
}

/// The package's io error, as a splice that cannot start on it returns it.
pub(crate) fn into_io(error: PackageError) -> io::Error {
    let kind = match &error {
        PackageError::Unreadable { cause, .. } => cause.kind(),
        _ => io::ErrorKind::InvalidData,
    };
    io::Error::new(kind, error)
}

/// Whether `files`, the package's servable files by name, hold every file `page` and `scripts`
/// load from the package and every name the scripts import from it.
pub(crate) fn check(
    dir: &Path,
    scripts: &[(&str, &str)],
    page: &str,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<(), PackageError> {
    let available_scripts: BTreeSet<&str> = scripts.iter().map(|(name, _)| *name).collect();
    if let Some(missing) = referenced_local_scripts(scripts)
        .into_iter()
        .find(|name| !available_scripts.contains(name.as_str()))
    {
        return Err(PackageError::Missing {
            dir: dir.to_owned(),
            file: missing,
        });
    }
    let imports = package_imports(scripts);
    let mut needed: BTreeSet<&str> = imports.keys().map(String::as_str).collect();
    needed.extend(page_package_files(page));
    if let Some(file) = needed.iter().find(|file| !files.contains_key(**file)) {
        return Err(PackageError::Missing {
            dir: dir.to_owned(),
            file: (*file).to_owned(),
        });
    }
    for (file, names) in &imports {
        let exported = exports(&String::from_utf8_lossy(&files[file]));
        let missing: Vec<String> = names.difference(&exported).cloned().collect();
        if !missing.is_empty() {
            return Err(PackageError::Exports {
                dir: dir.to_owned(),
                file: file.clone(),
                names: missing,
            });
        }
    }
    Ok(())
}

/// Local versioned worker or worklet scripts loaded via `new URL("./<name>.js", import.meta.url)`.
fn referenced_local_scripts(scripts: &[(&str, &str)]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for (_, source) in scripts {
        for rest in source.split("new URL(").skip(1) {
            let trimmed = rest.trim_start();
            let Some(quote) = trimmed.as_bytes().first().copied() else {
                continue;
            };
            if quote != b'"' && quote != b'\'' {
                continue;
            }
            let after_quote = &trimmed[1..];
            let Some(end) = after_quote.find(char::from(quote)) else {
                continue;
            };
            let specifier = &after_quote[..end];
            let after_spec = after_quote[end + 1..].trim_start();
            if !after_spec.starts_with(',') {
                continue;
            }
            if !after_spec[1..].trim_start().starts_with("import.meta.url") {
                continue;
            }
            if let Some(name) = specifier.strip_prefix("./") {
                if name.ends_with(".js") && is_asset_name(name) {
                    found.insert(name.to_owned());
                }
            }
        }
    }
    found
}

/// Whether `found`, the package's `build-id` file if it has one, holds `expected`.
fn check_build_id(dir: &Path, found: Option<&[u8]>, expected: &str) -> Result<(), PackageError> {
    let found = found.map(|id| String::from_utf8_lossy(id).trim_end().to_owned());
    if found.as_deref() == Some(expected) {
        return Ok(());
    }
    Err(PackageError::BuildId {
        dir: dir.to_owned(),
        expected: expected.to_owned(),
        found,
    })
}

/// Each package file the scripts import statically, with the export names they import from it.
fn package_imports(scripts: &[(&str, &str)]) -> BTreeMap<String, BTreeSet<String>> {
    let mut imports: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (_, source) in scripts {
        for (specifier, names) in static_imports(source) {
            if let Some(file) = specifier.strip_prefix(SCRIPT_PACKAGE_PREFIX) {
                imports.entry(file.to_owned()).or_default().extend(names);
            }
        }
    }
    imports
}

/// The package files the HTML entry loads, by the `{{v}}/pkg/<file>` addresses it names.
fn page_package_files(page: &str) -> Vec<&str> {
    let prefix = format!("{VERSION_PLACEHOLDER}/{PACKAGE_DIR}");
    page.split(prefix.as_str())
        .skip(1)
        .filter_map(|rest| rest.split(['"', '\'']).next())
        .collect()
}

/// Every static import of a module's source: its specifier and the export names it imports. A
/// namespace or bare import names none, but still needs its module.
fn static_imports(source: &str) -> Vec<(String, BTreeSet<String>)> {
    let mut imports = Vec::new();
    for (start, after) in statements(source, "import") {
        // `import(` and `import.meta` are expressions, not statements.
        if !after.starts_with(|c: char| c.is_whitespace() || matches!(c, '{' | '*' | '"' | '\'')) {
            continue;
        }
        // A clause holds no string, so the first one is the specifier.
        let tail = &source[start..];
        let Some(open) = tail.find(['"', '\'']) else {
            continue;
        };
        let quote = &tail[open..open + 1];
        let Some(length) = tail[open + 1..].find(quote) else {
            continue;
        };
        let specifier = &tail[open + 1..open + 1 + length];
        let clause = tail[..open].trim_end();
        let clause = clause.strip_suffix("from").unwrap_or(clause);
        imports.push((specifier.to_owned(), imported_names(clause)));
    }
    imports
}

/// The export names an import clause binds: its default binding as `default`, and each name in
/// braces by the name it is exported as.
fn imported_names(clause: &str) -> BTreeSet<String> {
    let (head, braced) = match clause.split_once('{') {
        Some((head, rest)) => (head, rest.split('}').next().unwrap_or_default()),
        None => (clause, ""),
    };
    let mut names = BTreeSet::new();
    let has_default = head
        .split(',')
        .map(str::trim)
        .any(|binding| !binding.is_empty() && !binding.starts_with('*'));
    if has_default {
        names.insert(DEFAULT.to_owned());
    }
    names.extend(
        braced
            .split(',')
            .filter_map(|item| item.split_whitespace().next())
            .map(str::to_owned),
    );
    names
}

/// The names a module's source exports, `default` included.
fn exports(source: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for (start, after) in statements(source, "export") {
        // Not `exports.x` or `exported = 1`.
        if !after.starts_with(|c: char| c.is_whitespace() || c == '{') {
            continue;
        }
        let declaration = after.trim_start();
        if let Some(list) = declaration.strip_prefix('{') {
            let list_start = start + (after.len() - list.len());
            let list = source[list_start..].split('}').next().unwrap_or_default();
            names.extend(
                list.split(',')
                    .filter_map(|item| item.split_whitespace().last())
                    .map(str::to_owned),
            );
        } else if declaration
            .strip_prefix(DEFAULT)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            names.insert(DEFAULT.to_owned());
        } else if let Some(name) = declared_name(declaration) {
            names.insert(name.to_owned());
        }
    }
    names
}

/// The name `class`, `function`, `function*`, `async function`, `const`, `let` or `var`
/// declares.
fn declared_name(declaration: &str) -> Option<&str> {
    let declaration = declaration
        .strip_prefix("async")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(declaration, str::trim_start);
    let rest = ["function", "class", "const", "let", "var"]
        .iter()
        .find_map(|keyword| {
            declaration
                .strip_prefix(keyword)
                .filter(|rest| rest.starts_with(|c: char| c.is_whitespace() || c == '*'))
        })?
        .trim_start();
    let rest = rest.strip_prefix('*').map_or(rest, str::trim_start);
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

/// Each line of `source` that starts with `keyword` after its indent: where the text after the
/// keyword starts in `source`, and that text to the end of the line.
fn statements<'a>(source: &'a str, keyword: &str) -> Vec<(usize, &'a str)> {
    let mut found = Vec::new();
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let indent = line.len() - line.trim_start().len();
        if let Some(after) = line[indent..].strip_prefix(keyword) {
            found.push((offset + indent + keyword.len(), after));
        }
        offset += line.len();
    }
    found
}

/// A file name of the page package that may be served: letters, digits and `. _ -` only, so it
/// cannot name a place outside the directory.
fn is_asset_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// The script or WebAssembly module a package file is served as; any other file is not served.
fn package_type(name: &str) -> Option<&'static str> {
    if name.ends_with(".wasm") {
        Some(WEBASSEMBLY)
    } else if name.ends_with(".js") {
        Some(JAVASCRIPT)
    } else {
        None
    }
}

/// Every servable regular file of `dir`, skipping symlinks and subdirectories, with its name, type
/// and bytes.
fn read_package(dir: &Path) -> io::Result<Vec<PackageFile>> {
    let mut package = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(content_type) = package_type(name).filter(|_| is_asset_name(name)) else {
            continue;
        };
        package.push((name.to_owned(), content_type, std::fs::read(&path)?));
    }
    Ok(package)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIR: &str = "pkg-under-test";
    const ENTRY: &str = "import init, { Tab, pick } from \"./pkg/page.js\";\n\
                         import { helper } from \"./helper.js\";\n";
    const PAGE_FIXTURE: &str = "<link rel=\"modulepreload\" href=\"{{v}}/pkg/page.js\">\n\
                                <link rel=\"preload\" href=\"{{v}}/pkg/page_bg.wasm\" as=\"fetch\">\n\
                                <script type=\"module\" src=\"{{v}}/entry.js\"></script>\n";
    /// Shaped as wasm-bindgen writes a module: classes, frozen enums, functions, and the
    /// initialiser exported last under `default`.
    const BINDGEN: &str = "export class Tab {\n    free() {}\n}\n\
                           export const Kind = Object.freeze({\n    A: 0, \"0\": \"A\",\n});\n\
                           export function pick(offered, can) {\n    return 0;\n}\n\
                           function __wbg_init(module) {}\n\
                           export { initSync, __wbg_init as default };\n";

    fn names(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    fn package(files: &[(&str, &str)]) -> BTreeMap<String, Vec<u8>> {
        files
            .iter()
            .map(|(name, body)| ((*name).to_owned(), body.as_bytes().to_vec()))
            .collect()
    }

    fn judge(files: &[(&str, &str)]) -> Result<(), PackageError> {
        check(
            Path::new(DIR),
            &[("entry.js", ENTRY)],
            PAGE_FIXTURE,
            &package(files),
        )
    }

    /// The page this splice serves imports the default and named exports of the package's
    /// script, and loads its WebAssembly by the HTML: an import read as nothing would pass any
    /// package.
    #[test]
    fn the_served_page_needs_the_package_script_by_its_imports_and_the_wasm_by_its_html() {
        let imports = package_imports(&crate::splice::SCRIPTS);
        let script: Vec<&String> = imports.keys().collect();
        assert_eq!(script, ["rdx_guest_page.js"]);
        let imported = &imports["rdx_guest_page.js"];
        assert!(imported.contains(DEFAULT), "{imported:?}");
        assert!(imported.contains("WebPassword"), "{imported:?}");
        assert!(imported.len() > 1, "{imported:?}");
        let html = page_package_files(crate::splice::PAGE);
        assert!(html.contains(&"rdx_guest_page_bg.wasm"), "{html:?}");
        let referenced = referenced_local_scripts(&crate::splice::SCRIPTS);
        for worker in ["sound-worklet.js", "video-worker.js", "password-worker.js"] {
            assert!(
                referenced.contains(worker),
                "missing {worker} in {referenced:?}"
            );
        }
    }

    #[test]
    fn a_missing_worker_or_worklet_script_referenced_by_new_url_fails_check() {
        let caller = "const u = new URL(\"./missing-worker.js\", import.meta.url);\n";
        let error = check(
            Path::new(DIR),
            &[("entry.js", ENTRY), ("caller.js", caller)],
            PAGE_FIXTURE,
            &package(&[("page.js", BINDGEN), ("page_bg.wasm", "")]),
        )
        .unwrap_err();
        let PackageError::Missing { file, .. } = error else {
            panic!("{error:?}");
        };
        assert_eq!(file, "missing-worker.js");
    }

    #[test]
    fn a_worker_script_s_missing_wasm_export_fails_check() {
        let worker = "import init, { WebPassword } from \"./pkg/page.js\";\n";
        let caller = "const u = new URL(\"./password-worker.js\", import.meta.url);\n";
        let error = check(
            Path::new(DIR),
            &[
                ("entry.js", ENTRY),
                ("caller.js", caller),
                ("password-worker.js", worker),
            ],
            PAGE_FIXTURE,
            &package(&[("page.js", BINDGEN), ("page_bg.wasm", "")]),
        )
        .unwrap_err();
        let PackageError::Exports { file, names, .. } = error else {
            panic!("{error:?}");
        };
        assert_eq!(file, "page.js");
        assert_eq!(names, &["WebPassword"]);
    }

    /// Every clause form names what it binds by the exported name, across lines too; a namespace
    /// or bare import needs its module and no name.
    #[test]
    fn an_import_names_its_module_and_the_exports_it_binds() {
        let source =
            "import first, {\n  a,\n  b as c,\n  default as d,\n} from \"./pkg/one.js\";\n\
                      import * as ns from './pkg/two.js';\n\
                      import \"./pkg/three.js\";\n\
                      import other, * as all from \"./pkg/four.js\";\n\
                      const later = await import(\"./pkg/five.js\");\n";
        assert_eq!(
            static_imports(source),
            [
                ("./pkg/one.js".to_owned(), names(&["a", "b", "default"])),
                ("./pkg/two.js".to_owned(), names(&[])),
                ("./pkg/three.js".to_owned(), names(&[])),
                ("./pkg/four.js".to_owned(), names(&["default"])),
            ]
        );
    }

    #[test]
    fn a_module_exports_its_declarations_its_lists_and_its_default() {
        assert_eq!(
            exports(BINDGEN),
            names(&["Kind", "Tab", "default", "initSync", "pick"])
        );
        let source = "export let a = 1;\nexport var b;\nexport async function c() {}\n\
                      export function* d() {}\nexport default 1;\nexport {\n  e,\n  f as g,\n};\n";
        assert_eq!(
            exports(source),
            names(&["a", "b", "c", "d", "default", "e", "g"])
        );
    }

    #[test]
    fn a_package_with_every_file_and_export_the_page_needs_passes() {
        judge(&[("page.js", BINDGEN), ("page_bg.wasm", "")]).expect("a matching package");
    }

    #[test]
    fn a_package_that_lacks_exports_names_exactly_those_missing() {
        let old = "export class Tab {}\nexport { initSync, __wbg_init as default };\n";
        let error = judge(&[("page.js", old), ("page_bg.wasm", "")]).unwrap_err();
        let PackageError::Exports { file, names, .. } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(file, "page.js");
        assert_eq!(names, &["pick"]);
        let said = error.to_string();
        assert!(said.contains(DIR) && said.contains("pick"), "{said}");
    }

    #[test]
    fn a_package_without_the_wasm_the_page_loads_fails() {
        let error = judge(&[("page.js", BINDGEN)]).unwrap_err();
        let PackageError::Missing { file, .. } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(file, "page_bg.wasm");
        assert!(error.to_string().contains("page_bg.wasm"), "{error}");
    }

    /// `--check` passes a relay build's package only with that build's own id.
    #[test]
    fn a_relay_build_needs_its_own_build_id_in_the_package() {
        let dir = Path::new(DIR);
        check_build_id(dir, Some(b"relay-1\n"), "relay-1").expect("the same id");
        for (file, found) in [(Some(&b"relay-0\n"[..]), Some("relay-0")), (None, None)] {
            let error = check_build_id(dir, file, "relay-1").unwrap_err();
            let PackageError::BuildId {
                expected,
                found: was,
                ..
            } = &error
            else {
                panic!("{error:?}");
            };
            assert_eq!(expected, "relay-1");
            assert_eq!(was.as_deref(), found);
            assert!(error.to_string().contains("relay-1"), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_package_skips_symlinked_assets() {
        let base = std::env::temp_dir().join(format!("rdx-pkg-symlink-{}", std::process::id()));
        let pkg = base.join("pkg");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&pkg).unwrap();
        let outside = base.join("outside.js");
        std::fs::write(&outside, b"export default 1;\n").unwrap();
        std::os::unix::fs::symlink(&outside, pkg.join("linked.js")).unwrap();
        std::fs::write(pkg.join("real.js"), b"export default 2;\n").unwrap();
        let files = read_package(&pkg).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "real.js");
        let _ = std::fs::remove_dir_all(&base);
    }
}
