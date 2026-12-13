use std::{
    ffi::OsString,
    fs::File,
    io::{self, IsTerminal, Read, Write},
    net::TcpListener,
    os::unix::fs::MetadataExt,
    path::Path,
};

use headroom_subscription_auth::{chatgpt, Error};
use rustix::fs::{self, AtFlags, Mode, OFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

type Result<T> = std::result::Result<T, &'static str>;
const PROFILE: &str = "Check the private profile path, ownership and permissions.";
const SIGN_IN: &str = "Sign-in failed or expired. Start a fresh attempt.";
const TERMINAL: &str = "A private interactive terminal is required.";
const INFERENCE: &str = "No completed response. Check model access and usage before trying again.";

enum Command<'a> {
    Register(&'a str),
    Models(&'a str),
    ChatGpt(&'a str, &'a str),
    #[cfg(feature = "copilot-sdk")]
    Copilot(&'a str, &'a str, &'a str),
}

fn parse(args: &[String]) -> Result<Command<'_>> {
    if args
        .iter()
        .any(|s| s.is_empty() || s.chars().any(char::is_control))
    {
        return Err(super::HELP);
    }
    match args {
        [p, a, path] if p == "chatgpt" && a == "register" => Ok(Command::Register(path)),
        [p, a, path] if p == "chatgpt" && a == "models" => Ok(Command::Models(path)),
        [p, a, path, model] if p == "chatgpt" && a == "--allow-inference" => {
            Ok(Command::ChatGpt(path, model))
        }
        #[cfg(feature = "copilot-sdk")]
        [p, a, app, package, model] if p == "copilot" && a == "--allow-inference" => {
            Ok(Command::Copilot(app, package, model))
        }
        _ => Err(super::HELP),
    }
}

fn prompt(reader: impl Read) -> Result<String> {
    let mut text = String::new();
    reader
        .take(1024 * 1024 + 1)
        .read_to_string(&mut text)
        .map_err(|_| super::HELP)?;
    if text.trim().is_empty() || text.len() > 1024 * 1024 {
        return Err(super::HELP);
    }
    Ok(text)
}

pub(super) async fn run(args: &[String]) -> Result<()> {
    #[cfg(feature = "copilot-sdk")]
    if let [provider, action, package] = args {
        if provider == "copilot" && action == "verify-runtime" {
            let _runtime = headroom_subscription_auth::copilot::Runtime::verify(Path::new(package))
                .map_err(|_| "Unsupported or invalid Copilot runtime package.")?;
            return writeln!(io::stdout().lock(), "{{\"runtime_verified\":true}}")
                .map_err(|_| "Cannot write the result.");
        }
    }
    let command = parse(args)?;
    let mut tty = File::options()
        .write(true)
        .open("/dev/tty")
        .map_err(|_| TERMINAL)?;
    if !tty.is_terminal() {
        return Err(TERMINAL);
    }
    let output = match command {
        Command::Register(path) => openai(path, true, None, &mut tty).await?,
        Command::Models(path) => openai(path, false, None, &mut tty).await?,
        Command::ChatGpt(path, model) => {
            let text = prompt(io::stdin())?;
            openai(path, false, Some((model, &text)), &mut tty).await?
        }
        #[cfg(feature = "copilot-sdk")]
        Command::Copilot(app, package, model) => {
            use headroom_subscription_auth::copilot::{Login, Runtime};
            let text = prompt(io::stdin())?;
            let runtime = Runtime::verify(Path::new(package))
                .map_err(|_| "Unsupported or invalid Copilot runtime package.")?;
            let login = Login::start(app).await.map_err(|_| SIGN_IN)?;
            let (url, code) = login.verification();
            writeln!(
                tty,
                "Review the GitHub App at {url} and enter {code} only there."
            )
            .map_err(|_| TERMINAL)?;
            let session = login.finish().await.map_err(|_| SIGN_IN)?;
            let answer = session
                .prompt(runtime, model, &text)
                .await
                .map_err(|_| INFERENCE)?;
            json!({"text":answer})
        }
    };
    // JSON escaping keeps provider-supplied terminal control codes inert.
    writeln!(io::stdout().lock(), "{output}").map_err(|_| "Cannot write the result.")
}

async fn openai(
    path: &str,
    register: bool,
    request: Option<(&str, &str)>,
    tty: &mut File,
) -> Result<Value> {
    let file = Profile::open(Path::new(path))?;
    if register {
        file.expect_new()?;
    }
    let host = file.host(register)?;
    let registration = if register {
        None
    } else {
        let saved: Saved = file.load()?;
        if saved.host != host {
            return Err(PROFILE);
        }
        Some(saved.registration)
    };
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|_| SIGN_IN)?;
    let login = chatgpt::Login::start(&listener, &host, registration).map_err(|_| PROFILE)?;
    let mut session = login
        .continue_in_browser(listener, |url| {
            writeln!(
                tty,
                "Continue with ChatGPT in this computer's browser: {url}"
            )
            .map_err(|_| Error::InvalidConfiguration)
        })
        .await
        .map_err(|_| SIGN_IN)?;
    let outcome = async {
        if register {
            file.save(&Saved {
                host,
                registration: session.registration(),
            })?;
        }
        match request {
            Some((model, input)) => {
                let text = session.prompt(model, input).await.map_err(|e| match e {
                    Error::InvalidRequest => {
                        "Choose a visible model from this account with chatgpt models."
                    }
                    _ => INFERENCE,
                })?;
                Ok(json!({"text":text}))
            }
            None => {
                let items = session
                    .visible_models()
                    .await
                    .map_err(|_| "Could not load this account's model list.")?;
                Ok(json!({"models":items}))
            }
        }
    }
    .await;
    if session.sign_out().await.is_err() {
        eprintln!("Remote revocation not confirmed. Disconnect the app in ChatGPT Settings.");
    }
    outcome
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    host: String,
    registration: chatgpt::Registration,
}

// Bind a private directory handle throughout browser interaction. Do not
// follow a profile symlink, overwrite an account, or open ambient state.
const HOST_ID: &str = ".headroom-host-id";
struct Profile {
    dir: File,
    name: OsString,
}

impl Profile {
    fn open(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(PROFILE);
        }
        let name = path.file_name().ok_or(PROFILE)?.to_owned();
        if name == HOST_ID {
            return Err(PROFILE);
        }
        let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let dir = File::from(
            fs::open(path.parent().ok_or(PROFILE)?, flags, Mode::empty()).map_err(|_| PROFILE)?,
        );
        let meta = dir.metadata().map_err(|_| PROFILE)?;
        if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o777 != 0o700 {
            return Err(PROFILE);
        }
        Ok(Self { dir, name })
    }

    fn expect_new(&self) -> Result<()> {
        match fs::statat(&self.dir, &self.name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => Ok(()),
            _ => Err(PROFILE),
        }
    }

    // One opaque installation ID shared across profiles in this directory.
    // Persist it before the first browser handoff, even if the user cancels.
    fn host(&self, register: bool) -> Result<String> {
        let id_file = Self {
            dir: self.dir.try_clone().map_err(|_| PROFILE)?,
            name: HOST_ID.into(),
        };
        if register && id_file.expect_new().is_ok() {
            id_file.save(&uuid::Uuid::new_v4().urn().to_string())?;
        }
        id_file.load()
    }

    fn load<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = File::from(
            fs::openat(&self.dir, &self.name, flags, Mode::empty()).map_err(|_| PROFILE)?,
        );
        let meta = file.metadata().map_err(|_| PROFILE)?;
        if !meta.is_file()
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o777 != 0o600
            || meta.nlink() != 1
            || meta.len() > 4096
        {
            return Err(PROFILE);
        }
        let mut bytes = vec![];
        file.take(4097)
            .read_to_end(&mut bytes)
            .map_err(|_| PROFILE)?;
        if bytes.len() > 4096 {
            return Err(PROFILE);
        }
        serde_json::from_slice(&bytes).map_err(|_| PROFILE)
    }

    fn save(&self, saved: &impl Serialize) -> Result<()> {
        let bytes = serde_json::to_vec(saved).map_err(|_| PROFILE)?;
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut file = File::from(
            fs::openat(&self.dir, &self.name, flags, Mode::RUSR | Mode::WUSR)
                .map_err(|_| PROFILE)?,
        );
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| PROFILE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_implicit_inference_or_prompt_arguments() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(parse(&args(&["chatgpt", "--allow-inference", "/x", "m"])).is_ok());
        assert!(parse(&args(&["chatgpt", "/x", "m"])).is_err());
        assert!(parse(&args(&[
            "chatgpt",
            "--allow-inference",
            "/x",
            "m",
            "prompt"
        ]))
        .is_err());
        assert!(parse(&args(&["copilot", "app", "/sdk", "m"])).is_err());
        assert!(parse(&args(&["chatgpt", "models", "/tmp\nx"])).is_err());
        assert!(prompt(&b" "[..]).is_err());
        assert!(prompt(&vec![b'x'; 1024 * 1024 + 1][..]).is_err());
        assert_eq!(prompt(&b"test\n"[..]), Ok("test\n".to_owned()));
    }

    #[test]
    fn metadata_only_private_profile_never_overwritten_or_followed() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let path = dir.path().join("work");
        let saved: Saved = serde_json::from_value(json!({
            "host":"urn:uuid:8f31bba3-7bb6-431d-948a-daa2356d9a17",
            "registration":{"client":"oaiapp_test","subject_binding":"f".repeat(43)}
        }))
        .unwrap();
        let profile = Profile::open(&path).unwrap();
        assert!(profile.host(false).is_err());
        let host = profile.host(true).unwrap();
        assert!(host.starts_with("urn:uuid:"));
        assert_eq!(uuid::Uuid::parse_str(&host).unwrap().get_version_num(), 4);
        assert_eq!(profile.host(false).unwrap(), host);
        assert_eq!(
            Profile::open(&dir.path().join("second"))
                .unwrap()
                .host(true)
                .unwrap(),
            host
        );
        assert!(Profile::open(&dir.path().join(HOST_ID)).is_err());
        assert!(profile.expect_new().is_ok());
        profile.save(&saved).unwrap();
        assert!(profile.expect_new().is_err());
        assert!(profile.save(&saved).is_err());
        assert_eq!(profile.load::<Saved>().unwrap().host, saved.host);
        let data = std::fs::read_to_string(&path).unwrap();
        assert!(!data.contains("token"));
        let link = dir.path().join("link");
        symlink(&path, &link).unwrap();
        let linked = Profile::open(&link).unwrap();
        assert!(linked.load::<Saved>().is_err());
        assert!(linked.save(&saved).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(profile.load::<Saved>().is_err());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Profile::open(&path).is_err());
    }
}
