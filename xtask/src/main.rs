use std::path::Path;
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for (script, args) in [
        ("scripts/windows.ps1", &["-Installer"][..]),
        (
            "scripts/android.ps1",
            &["-Abi", "all", "-Variant", "local"][..],
        ),
    ] {
        let result = Command::new("powershell.exe")
            .current_dir(root)
            // Windows PowerShell 5.1 must load its own modules even when launched from pwsh.
            .env_remove("PSModulePath")
            .args(["-NoProfile", "-NonInteractive", "-File", script])
            .args(args)
            .status();
        match result {
            Ok(status) if status.success() => {}
            Ok(status) => {
                eprintln!("{script} failed ({status})");
                return ExitCode::FAILURE;
            }
            Err(err) => {
                eprintln!("Cannot start {script}: {err}");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}
