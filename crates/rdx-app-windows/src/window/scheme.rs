//! The `rdx` URL scheme, which a browser hands a guest link (`rdx://guest/…`) to: the values
//! that make it start this app with `--rdx-guest <link>`. The app writes them for this
//! account alone, under `HKEY_CURRENT_USER`, each time it starts as the app ([`super::win`]
//! writes only those that differ); they name its own executable, so the last build and
//! channel to start owns the scheme.
//!
//! Windows hands the link to the program only on its command line, which this account's
//! other processes can read while the launched one runs; the launched process hands it to a
//! running app over the single-instance pipe and ends.

use super::args::GUEST_FLAG;

/// The scheme's key, under `HKEY_CURRENT_USER`.
pub const KEY: &str = r"Software\Classes\rdx";
/// The key whose default value is the command the scheme runs.
pub const COMMAND_KEY: &str = r"Software\Classes\rdx\shell\open\command";

/// One string value of the scheme: in `key`, the value `name` (empty for the key's default
/// value) holds `data`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Value {
    pub key: &'static str,
    pub name: &'static str,
    pub data: String,
}

/// The values that make the scheme start the executable at `exe`, or None where that path
/// cannot be quoted whole on a command line: one that is empty, holds a quote (which no
/// Windows file name does), ends in a backslash, which would escape the closing quote, or
/// holds a `%`, which the shell would read as a place for the link (`%1`) or another value.
pub fn values(exe: &str) -> Option<[Value; 3]> {
    if exe.is_empty() || exe.contains(['"', '%']) || exe.ends_with('\\') {
        return None;
    }
    Some([
        Value {
            key: KEY,
            name: "",
            data: "URL:rdx".to_owned(),
        },
        // Marks the key as a URL scheme; its data is empty.
        Value {
            key: KEY,
            name: "URL Protocol",
            data: String::new(),
        },
        Value {
            key: COMMAND_KEY,
            name: "",
            data: format!("\"{exe}\" {GUEST_FLAG} \"%1\""),
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The command quotes the executable's path, spaces and all, and the link Windows puts
    /// in place of `%1`, so that the app is started with the flag and the one link; a path
    /// that cannot be quoted whole gives no command at all.
    #[test]
    fn the_scheme_starts_this_executable_with_the_link_quoted_after_the_flag() {
        let exe = r"C:\Profiles\Example User\AppData\Local\RDX App\rdx-app-windows.exe";
        let [name, protocol, command] = values(exe).unwrap();
        assert_eq!(
            (name.key, name.name, name.data.as_str()),
            (KEY, "", "URL:rdx")
        );
        assert_eq!(
            (protocol.key, protocol.name, protocol.data.as_str()),
            (KEY, "URL Protocol", "")
        );
        assert_eq!(command.key, COMMAND_KEY);
        assert_eq!(command.name, "");
        assert_eq!(
            command.data,
            r#""C:\Profiles\Example User\AppData\Local\RDX App\rdx-app-windows.exe" --rdx-guest "%1""#
        );
        let unquotable = [
            "",
            r#"C:\RDX "App"\rdx-app-windows.exe"#,
            r"C:\RDX App\",
            r"C:\RDX %1 App\rdx-app-windows.exe",
        ];
        for unquotable in unquotable {
            assert_eq!(values(unquotable), None, "{unquotable}");
        }
    }
}
