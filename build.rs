use std::error::Error;
use std::io::ErrorKind;
use std::process::{Command, Stdio};

fn require_command(check_cmd: &str, check_args: Vec<&str>) -> Result<(), Box<dyn Error>> {
    match Command::new(&check_cmd)
        .args(check_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(_) => Ok(()), // found (even if --version returned non-zero)
        Err(e) if e.kind() == ErrorKind::NotFound => {
            Err(format!("{check_cmd} is required but not installed or not in PATH").into())
        }
        Err(e) => Err(format!("failed to invoke {check_cmd}: {e}").into()),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    require_command("ffmpeg", vec!["-version"])?;
    require_command("ffprobe", vec!["-version"])?;

    Ok(())
}
