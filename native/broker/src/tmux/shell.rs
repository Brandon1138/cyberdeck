use super::{Error, Executor, Mode, Result, tmux};
use std::{
    env,
    fs::{self, DirBuilder, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub const INTERACTIVE_SHELL_ZSHENV: &str = include_str!("zshenv");
pub const INTERACTIVE_SHELL_BASH_INIT: &str = include_str!("bash-init");
pub const INTERACTIVE_SHELL_BASH_LAUNCH: &str = include_str!("bash-launch.cjs");

pub struct ShellOptions<'a> {
    pub node_path: &'a str,
    pub shell: Option<&'a str>,
    pub inside_tmux: Option<bool>,
    pub zdotdir: Option<&'a str>,
    pub home: Option<&'a str>,
}

fn require_directory(path: &str, code: &'static str) -> Result<String> {
    if !Path::new(path).is_absolute() {
        return Err(Error::new(
            code,
            format!("Working directory must be absolute: {path}"),
        ));
    }
    fs::canonicalize(path)
        .ok()
        .filter(|p| p.is_dir())
        .map(|p| p.to_string_lossy().into_owned())
        .ok_or_else(|| {
            Error::new(
                code,
                format!("Working directory is not an accessible directory: {path}"),
            )
        })
}

struct Popup(PathBuf);
impl Drop for Popup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl Popup {
    fn create(shell: &str) -> Result<Self> {
        let dir = env::temp_dir().join(format!("cyberdeck-shell-{}", uuid::Uuid::new_v4()));
        DirBuilder::new().mode(0o700).create(&dir)?;
        let popup = Self(dir);
        fs::set_permissions(&popup.0, fs::Permissions::from_mode(0o700))?;
        let write = |name, body: &str| -> std::io::Result<()> {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(popup.0.join(name))?
                .write_all(body.as_bytes())
        };
        write("final-cwd", "")?;
        match shell {
            "zsh" => write(".zshenv", INTERACTIVE_SHELL_ZSHENV)?,
            "bash" => write("bash-init", INTERACTIVE_SHELL_BASH_INIT)?,
            _ => {}
        }
        Ok(popup)
    }
    fn selected(&self) -> Result<Option<String>> {
        let mut bytes = Vec::new();
        fs::File::open(self.0.join("final-cwd"))?
            .take(65536)
            .read_to_end(&mut bytes)?;
        if bytes.is_empty() {
            return Ok(None);
        }
        require_directory(
            &String::from_utf8_lossy(&bytes),
            "INTERACTIVE_SHELL_INVALID_RESULT",
        )
        .map(Some)
    }
}

pub async fn open_interactive_shell(
    exec: &dyn Executor,
    start: &str,
    options: ShellOptions<'_>,
) -> Result<Option<String>> {
    let shell = options
        .shell
        .map(str::to_owned)
        .or_else(|| env::var("SHELL").ok());
    let Some(shell) = shell.as_deref().filter(|s| Path::new(s).is_absolute()) else {
        return Err(Error::new(
            "INTERACTIVE_SHELL_UNSUPPORTED_SHELL",
            format!(
                "Cyberdeck's shell popup requires an absolute SHELL; received {}",
                shell.as_deref().unwrap_or("unset")
            ),
        ));
    };
    if !options
        .inside_tmux
        .unwrap_or_else(|| env::var_os("TMUX").is_some_and(|s| !s.is_empty()))
    {
        return Err(Error::new(
            "INTERACTIVE_SHELL_REQUIRES_TMUX",
            "Cyberdeck's shell popup requires Fleet to be running inside tmux",
        ));
    }
    let start = start.to_owned();
    let name = Path::new(shell)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_owned();
    let setup = name.clone();
    let (canonical, popup) = tokio::task::spawn_blocking(move || -> Result<_> {
        Ok((
            require_directory(&start, "INTERACTIVE_SHELL_INVALID_START")?,
            Popup::create(&setup)?,
        ))
    })
    .await
    .map_err(std::io::Error::other)??;
    let dir = popup.0.display();
    let cwd = format!("CYBERDECK_SHELL_CWD={dir}/final-cwd");
    let mut args = vec![
        "display-popup",
        "-E",
        "-d",
        &canonical,
        "-w",
        "90%",
        "-h",
        "85%",
        "-T",
        "Cyberdeck · shell · ctrl+d or exit to close",
    ];
    let (zdotdir, real, init);
    match name.as_str() {
        "zsh" => {
            zdotdir = format!("ZDOTDIR={dir}");
            let home = options
                .zdotdir
                .map(str::to_owned)
                .or_else(|| env::var("ZDOTDIR").ok())
                .or_else(|| options.home.map(str::to_owned))
                .or_else(|| env::home_dir().map(|p| p.to_string_lossy().into_owned()))
                .unwrap_or_default();
            real = format!("CYBERDECK_SHELL_ZDOTDIR={home}");
            args.extend(["-e", &zdotdir, "-e", &cwd, "-e", &real, shell, "-li"]);
        }
        "bash" => {
            init = format!("CYBERDECK_SHELL_BASH_INIT={dir}/bash-init");
            args.extend([
                "-e",
                &cwd,
                "-e",
                &init,
                options.node_path,
                "--input-type=commonjs",
                "-e",
                INTERACTIVE_SHELL_BASH_LAUNCH,
                shell,
            ]);
        }
        _ => args.extend([shell, "-li"]),
    }
    let output = tmux(exec, &args, Mode::Inherit).await;
    tokio::task::spawn_blocking(move || {
        if let Some(message) = output.error {
            return Err(Error::new("", message));
        }
        popup.selected()
    })
    .await
    .map_err(std::io::Error::other)?
}
