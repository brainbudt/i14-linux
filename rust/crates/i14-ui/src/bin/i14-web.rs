//! HTTP dashboard entry point. No listener is opened until options validate.
use i14_ui::web::{read_token_file, RealWebBackend, WebServer, DEFAULT_BIND};
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

const USAGE: &str = "i14-web [--bind IP:PORT] (--token-file PATH | --allow-unauthenticated)
Default: 127.0.0.1:8080. Only loopback addresses are supported.
Use a private token file and an SSH tunnel for remote access.";

#[cfg(target_os = "linux")]
fn effective_uid() -> Result<u32, String> {
    // /proc/self/status lists real, effective, saved and filesystem UIDs, in order.
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|line| line.strip_prefix("Uid:"))?
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()
        })
        .ok_or_else(|| "Cannot check effective UID".into())
}

#[cfg(not(target_os = "linux"))]
fn effective_uid() -> Result<u32, String> {
    let id = std::process::Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .map_err(|_| "Cannot check effective UID")?;
    if id.status.success() {
        if let Some(uid) = std::str::from_utf8(&id.stdout)
            .ok()
            .and_then(|s| s.trim_end().parse().ok())
        {
            return Ok(uid);
        }
    }
    Err("Cannot check effective UID".into())
}

fn options(mut args: impl Iterator<Item = OsString>) -> Result<Option<WebServer>, String> {
    let mut bind = None;
    let mut token_file = None;
    let mut allow = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(None),
            Some("--bind") if bind.is_none() => {
                bind = Some(
                    args.next()
                        .ok_or("Missing bind address")?
                        .into_string()
                        .map_err(|_| "Invalid bind address")?,
                );
            }
            Some("--token-file") if token_file.is_none() => {
                token_file = Some(
                    args.next()
                        .filter(|s| !s.as_encoded_bytes().starts_with(b"--"))
                        .ok_or("Missing token file")?,
                );
            }
            Some("--allow-unauthenticated") if !allow => allow = true,
            _ => return Err("Unknown or duplicate option".into()),
        }
    }
    let addr: SocketAddr = bind
        .as_deref()
        .unwrap_or(DEFAULT_BIND)
        .parse()
        .map_err(|_| "Invalid bind address")?;
    if allow && token_file.is_some() {
        return Err("Choose exactly one authentication mode".into());
    }
    let token = token_file
        .as_deref()
        .map(Path::new)
        .map(|path| read_token_file(path, effective_uid()?))
        .transpose()?;
    WebServer::new(addr, token, allow).map(Some)
}

fn run() -> Result<(), String> {
    let Some(server) = options(std::env::args_os().skip(1))? else {
        println!("{USAGE}");
        return Ok(());
    };
    i14_sys::term_signal::install();
    let listener = server.bind().map_err(|e| e.to_string())?;
    eprintln!(
        "i14-web: {}",
        listener.local_addr().map_err(|e| e.to_string())?
    );
    server
        .serve(listener, &RealWebBackend, &AtomicBool::new(false))
        .map_err(|e| e.to_string())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("i14-web: {e}\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use i14_ui::web::TOKEN_LIMIT;
    use std::fs::{self, OpenOptions, Permissions};
    use std::io::Write;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};

    #[test]
    fn token_file_requires_private_permissions_and_ownership() {
        let dir = std::env::temp_dir().join(format!("i14-web-token-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        #[cfg(target_os = "linux")]
        let path = dir.join(OsString::from_vec(vec![b't', 0xff]));
        #[cfg(not(target_os = "linux"))]
        let path = dir.join("private token");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        writeln!(file, "test-only\r").unwrap();
        let from_path = |path: &Path| {
            options([OsString::from("--token-file"), path.as_os_str().to_owned()].into_iter())
        };
        // The CLI passes non-UTF-8 names to open(), including on filesystems that reject them.
        let raw_path = dir.join(OsString::from_vec(vec![0xff]));
        assert!(from_path(&raw_path)
            .err()
            .is_some_and(|e| e.starts_with("Cannot open token file")));
        assert!(from_path(&path).is_ok());
        let uid = effective_uid().unwrap();
        assert_eq!(read_token_file(&path, uid).unwrap(), "test-only");
        assert!(read_token_file(&path, uid.wrapping_add(1)).is_err());
        assert!(options(
            [
                "--bind".into(),
                "0.0.0.0:0".into(),
                "--token-file".into(),
                path.clone().into_os_string()
            ]
            .into_iter()
        )
        .is_err());
        let link = dir.join("link");
        symlink(&path, &link).unwrap();
        assert!(from_path(&link).is_err());
        for mode in [0o640, 0o604, 0o610] {
            fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            assert!(from_path(&path).is_err());
        }
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, vec![b'x'; TOKEN_LIMIT + 100]).unwrap();
        assert!(from_path(&path).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_utf8_option_and_bind_fail_cleanly() {
        let bad = OsString::from_vec(vec![0xff]);
        assert!(options([bad.clone()].into_iter()).is_err());
        assert!(options(["--bind".into(), bad].into_iter()).is_err());
    }

    #[test]
    fn cli_refuses_ambiguous_or_exposed_authentication() {
        for args in [
            "",
            "--bind 0.0.0.0:0 --allow-unauthenticated",
            "--bind 0.0.0.0:0 --token example",
            "--token example",
            "--token --allow-unauthenticated",
            "--token example --allow-unauthenticated",
            "--token-file",
            "--bind host:0",
        ] {
            assert!(
                options(args.split_whitespace().map(OsString::from)).is_err(),
                "{args}"
            );
        }
        for args in ["--help", "--allow-unauthenticated"] {
            assert!(options(args.split_whitespace().map(OsString::from)).is_ok());
        }
    }
}
