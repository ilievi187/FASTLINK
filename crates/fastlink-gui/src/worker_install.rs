//! Fixed remote installer for a separately authorized SSH action.

pub(crate) const WORKER_INSTALL_COMMAND: &str = "sh -s";
pub(crate) const WORKER_INSTALL_SUCCESS: &str = "FASTLINK_WORKER_INSTALLED b12521";
pub(crate) const WORKER_INSTALL_RELATIVE_BINARY: &str =
    ".local/fastlink/workers/llama-b12521/ggml-rpc-server";
pub(crate) const WORKER_INSTALL_SCRIPT: &str = r#"
set -eu
error() { printf '%s\n' "FASTLINK_WORKER_INSTALL: $*" >&2; exit 1; }

url='https://github.com/ggml-org/llama.cpp/releases/download/b12521/llama-b12521-bin-ubuntu-x64.tar.gz'
sha='ab8343cb39e17a18f183ce0a35543a6c3dcc15fb287f55909dd182cb975e345e'
expected_size=23852655
bundle='llama-b12521'

for tool in uname curl tar gzip sha256sum wc mktemp mkdir rm mv; do
    command -v "$tool" >/dev/null 2>&1 || error "required command missing: $tool"
done
[ "$(uname -s)" = Linux ] && [ "$(uname -m)" = x86_64 ] ||
    error 'this package supports only Linux x86_64 CPU workers'
case "$HOME" in /*) ;; *) error 'HOME is not absolute' ;; esac
[ -d "$HOME" ] && [ ! -L "$HOME" ] || error 'HOME is not a regular directory'

umask 077
ensure_dir() {
    [ ! -L "$1" ] || error "refusing symbolic link: $1"
    if [ ! -d "$1" ]; then
        mkdir -- "$1" 2>/dev/null || [ -d "$1" ] || error "cannot create directory: $1"
    fi
    [ -d "$1" ] && [ ! -L "$1" ] || error "not a regular directory: $1"
}
ensure_dir "$HOME/.local"
ensure_dir "$HOME/.local/fastlink"
base="$HOME/.local/fastlink/workers"
ensure_dir "$base"
destination="$base/$bundle"
if [ -e "$destination" ] || [ -L "$destination" ]; then
    error "destination already exists; not overwriting: $destination"
fi

stage=$(mktemp -d "$base/.install.$bundle.XXXXXXXX") || error 'cannot create staging directory'
cleanup() { rm -rf -- "$stage"; }
trap cleanup 0
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

archive="$stage/download.tar.gz"
if curl -q --fail --silent --show-error --location --max-redirs 5 \
        --proto '=https' --proto-redir '=https' --tlsv1.2 \
        --connect-timeout 8 --max-time 40 --max-filesize "$expected_size" \
        --output "$archive" -- "$url"; then
    :
else
    status=$?
    [ "$status" -ne 28 ] || error 'download timed out after 40 seconds'
    error "download failed (curl exit $status)"
fi
[ "$(wc -c < "$archive")" -eq "$expected_size" ] || error 'unexpected download size'
actual=$(sha256sum < "$archive") || error 'could not checksum download'
[ "$actual" = "$sha  -" ] || error 'download SHA-256 does not match the pinned release'

# Only the pinned binary and sibling GGML libraries are needed. Relative
# symlinks in this verified archive point to other sibling libraries.
mkdir -- "$stage/payload"
tar -xzf "$archive" -C "$stage/payload" --no-same-owner --no-same-permissions \
    --wildcards "$bundle/ggml-rpc-server" "$bundle/libggml*.so*" ||
    error 'could not unpack the pinned RPC worker'
payload="$stage/payload/$bundle"
binary="$payload/ggml-rpc-server"
[ -f "$binary" ] && [ -x "$binary" ] && [ ! -L "$binary" ] ||
    error 'archive is missing an executable ggml-rpc-server'
for library in libggml.so.1 libggml-base.so.1 libggml-rpc.so; do
    [ -f "$payload/$library" ] || error "archive is missing $library"
done

# Stage is on the same filesystem; GNU mv -n also covers a concurrent install.
mv -T -n -- "$payload" "$destination" || error 'could not publish worker'
[ ! -e "$payload" ] && [ ! -L "$payload" ] ||
    error "destination appeared during installation; not overwriting: $destination"
printf '%s\n' 'FASTLINK_WORKER_INSTALLED b12521'
"#;

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::PathBuf;
    use std::process::{Command, Output, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
        home: PathBuf,
        tools: PathBuf,
        archive: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "fastlink-installer-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            let home = root.join("home with spaces");
            let tools = root.join("tools");
            let input = root.join("input");
            let bundle = input.join("llama-b12521");
            let archive = root.join("fixture.tar.gz");
            fs::create_dir(&home).unwrap();
            fs::create_dir(&tools).unwrap();
            fs::create_dir_all(&bundle).unwrap();
            let worker = bundle.join("ggml-rpc-server");
            fs::write(&worker, "#!/bin/sh\nexit 91\n").unwrap();
            fs::set_permissions(&worker, fs::Permissions::from_mode(0o755)).unwrap();
            for library in ["libggml.so.1", "libggml-base.so.1", "libggml-rpc.so"] {
                fs::write(bundle.join(library), b"dummy library").unwrap();
            }
            assert!(Command::new("tar")
                .arg("-czf")
                .arg(&archive)
                .arg("-C")
                .arg(input)
                .arg("llama-b12521")
                .status()
                .unwrap()
                .success());
            for tool in [
                "uname",
                "tar",
                "gzip",
                "sha256sum",
                "wc",
                "mktemp",
                "mkdir",
                "rm",
                "mv",
                "cp",
            ] {
                let found = Command::new("sh")
                    .args(["-c", "command -v \"$1\"", "sh", tool])
                    .output()
                    .unwrap();
                assert!(found.status.success(), "test utility missing: {tool}");
                symlink(
                    String::from_utf8(found.stdout).unwrap().trim(),
                    tools.join(tool),
                )
                .unwrap();
            }
            let f = Self {
                root,
                home,
                tools,
                archive,
            };
            f.curl(r#"while [ "$#" -gt 0 ]; do
if [ "$1" = --output ]; then out=$2; shift; fi
if [ "$1" = -- ]; then shift; break; fi
shift
done
[ "$#" -eq 1 ] && [ "$1" = 'https://github.com/ggml-org/llama.cpp/releases/download/b12521/llama-b12521-bin-ubuntu-x64.tar.gz' ] || exit 92
cp -- "$FASTLINK_FIXTURE_ARCHIVE" "$out""#);
            f
        }

        fn curl(&self, script: &str) {
            let curl = self.tools.join("curl");
            fs::write(&curl, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
            fs::set_permissions(curl, fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn script(&self) -> String {
            let sha = Command::new("sha256sum")
                .arg(&self.archive)
                .output()
                .unwrap();
            assert!(sha.status.success());
            let sha = String::from_utf8(sha.stdout).unwrap();
            WORKER_INSTALL_SCRIPT
                .replace(
                    "ab8343cb39e17a18f183ce0a35543a6c3dcc15fb287f55909dd182cb975e345e",
                    sha.split_whitespace().next().unwrap(),
                )
                .replace(
                    "expected_size=23852655",
                    &format!(
                        "expected_size={}",
                        fs::metadata(&self.archive).unwrap().len()
                    ),
                )
        }

        fn run(&self, script: &str) -> Output {
            let mut ssh_side = Command::new("/bin/sh")
                .arg("-s")
                .env_clear()
                .env("HOME", &self.home)
                .env("PATH", &self.tools)
                .env("FASTLINK_FIXTURE_ARCHIVE", &self.archive)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            ssh_side
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            ssh_side.wait_with_output().unwrap()
        }

        fn worker(&self) -> PathBuf {
            self.home.join(WORKER_INSTALL_RELATIVE_BINARY)
        }

        fn error(&self, output: Output, needle: &str) {
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(!output.status.success());
            assert!(stderr.contains(needle), "{stderr}");
            assert!(output.stdout.is_empty());
            let base = self.home.join(".local/fastlink/workers");
            if base.is_dir() {
                assert!(!fs::read_dir(base).unwrap().any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".install.")));
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn install_is_rootless_and_never_executes_the_worker() {
        let f = Fixture::new();
        let install = f.run(&f.script());
        assert!(
            install.status.success(),
            "{}",
            String::from_utf8_lossy(&install.stderr)
        );
        assert_eq!(
            String::from_utf8(install.stdout).unwrap().trim(),
            WORKER_INSTALL_SUCCESS
        );
        assert!(f.worker().is_file());
        assert!(f
            .worker()
            .parent()
            .unwrap()
            .join("libggml-rpc.so")
            .is_file());
        assert_eq!(
            fs::read_dir(f.worker().parent().unwrap().parent().unwrap())
                .unwrap()
                .count(),
            1
        );
        assert_eq!(WORKER_INSTALL_COMMAND, "sh -s");
    }

    #[test]
    fn existing_destination_file_or_link_is_never_overwritten() {
        for make_link in [false, true] {
            let f = Fixture::new();
            let dest = f.worker();
            fs::create_dir_all(dest.parent().unwrap().parent().unwrap()).unwrap();
            let dest = dest.parent().unwrap();
            if make_link {
                symlink("nonexistent", dest).unwrap();
            } else {
                fs::write(dest, b"preserve").unwrap();
            }
            f.error(f.run(&f.script()), "not overwriting");
            if make_link {
                assert_eq!(fs::read_link(dest).unwrap(), PathBuf::from("nonexistent"));
            } else {
                assert_eq!(fs::read(dest).unwrap(), b"preserve");
            }
        }
    }

    #[test]
    fn missing_tools_and_symlinked_parents_fail_closed() {
        let f = Fixture::new();
        fs::remove_file(f.tools.join("tar")).unwrap();
        f.error(f.run(&f.script()), "required command missing: tar");
        let f = Fixture::new();
        symlink(&f.root, f.home.join(".local")).unwrap();
        f.error(f.run(&f.script()), "refusing symbolic link:");
    }

    #[test]
    fn timeout_and_bad_checksum_leave_no_installation() {
        let f = Fixture::new();
        let script = f.script();
        let start = script.find("sha='").unwrap() + "sha='".len();
        let mut bad = script.clone();
        bad.replace_range(start..start + 64, &"0".repeat(64));
        f.error(f.run(&bad), "SHA-256 does not match");
        assert!(!f.worker().exists());
        f.curl("exit 28");
        f.error(f.run(&script), "download timed out");
        assert!(!f.worker().exists());
    }
}
