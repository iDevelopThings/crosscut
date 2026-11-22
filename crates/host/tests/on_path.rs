//! A program named without a directory starts from the `PATH` its process will have, in any
//! of `PATHEXT`'s forms: .NET global tools and npm commands are installed as `.cmd` shims.

use std::io::Read;
use std::path::PathBuf;

use crosscut_contracts::resource::{CpuClass, ProcessHost, ProcessSpec, RequestContext};
use crosscut_host::JobProcessHost;

#[test]
fn a_bare_program_name_starts_a_cmd_shim_on_the_processes_path() {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("on-path");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("crosscut-shim.cmd"), "@echo shimmed %1\r\n").unwrap();
    let path = format!(
        "{};{}",
        directory.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let host = JobProcessHost::new();
    let process = runtime
        .block_on(host.spawn(
            &RequestContext::background(),
            ProcessSpec {
                label: "shim".into(),
                program: PathBuf::from("crosscut-shim"),
                args: vec!["--stdio".into()],
                working_directory: None,
                environment: vec![("PATH".into(), path)],
                expected_bytes: 0,
                cpu: CpuClass::Background,
            },
        ))
        .unwrap_or_else(|e| panic!("{e}"));
    let mut out = String::new();
    process
        .take_streams()
        .unwrap()
        .stdout
        .read_to_string(&mut out)
        .unwrap();
    assert_eq!(out.trim(), "shimmed --stdio");
}
