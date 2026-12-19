//! Desktop notifications behind a small trait, so alert logic can be tested.

use anyhow::Result;

pub trait Notifier {
    fn notify(&self, title: &str, body: &str) -> Result<()>;
}

/// Windows toast notification.
#[cfg(windows)]
pub struct Toaster;

#[cfg(windows)]
impl Notifier for Toaster {
    fn notify(&self, title: &str, body: &str) -> Result<()> {
        use tauri_winrt_notification::Toast;
        Toast::new(Toast::POWERSHELL_APP_ID)
            .title(title)
            .text1(body)
            .show()
            .map_err(|e| anyhow::anyhow!("{e}"))
    }
}

/// Fallback where toasts are not available: print to stderr.
#[cfg(not(windows))]
pub struct StderrNotifier;

#[cfg(not(windows))]
impl Notifier for StderrNotifier {
    fn notify(&self, title: &str, body: &str) -> Result<()> {
        eprintln!("{title}: {body}");
        Ok(())
    }
}

/// The notifier for this platform.
pub fn platform() -> Box<dyn Notifier> {
    #[cfg(windows)]
    {
        Box::new(Toaster)
    }
    #[cfg(not(windows))]
    {
        Box::new(StderrNotifier)
    }
}
