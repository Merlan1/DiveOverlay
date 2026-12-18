//! Starting `ffmpeg` and `ffprobe`.

use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

static WITHOUT_CONSOLE: AtomicBool = AtomicBool::new(false);

/// For programs without a console on Windows, where every ffmpeg would open
/// one of its own. Programs that have one shouldn't call this: Ctrl+C would no
/// longer reach the ffmpeg they're waiting for.
pub fn run_without_console() {
    WITHOUT_CONSOLE.store(true, Ordering::Relaxed);
}

pub(crate) fn command(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    if WITHOUT_CONSOLE.load(Ordering::Relaxed) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}
