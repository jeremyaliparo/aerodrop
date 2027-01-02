// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Jeremy Aliparo

/// Returns `true` when the OS clipboard carries a password-manager sensitivity
/// hint (for example `ExcludeClipboardContentFromMonitorProcessing` on Windows).
pub fn is_clipboard_sensitive() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::DataExchange::{
            IsClipboardFormatAvailable, RegisterClipboardFormatW,
        };
        const MARKERS: [&str; 2] = [
            "ExcludeClipboardContentFromMonitorProcessing\0",
            "Clipboard Viewer Ignore\0",
        ];
        for marker in MARKERS {
            let wide: Vec<u16> = marker.encode_utf16().collect();
            let fmt = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
            if fmt != 0 && unsafe { IsClipboardFormatAvailable(fmt) } != 0 {
                return true;
            }
        }
        false
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Heuristic guard to avoid unattended auto-copying of PEM private key blocks.
pub fn looks_like_secret_text(text: &str) -> bool {
    text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_text_guard_detects_private_keys() {
        assert!(looks_like_secret_text(
            "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----"
        ));
        assert!(looks_like_secret_text(
            "-----BEGIN RSA PRIVATE KEY-----\nxyz\n-----END RSA PRIVATE KEY-----"
        ));
        assert!(!looks_like_secret_text("https://example.com/hello"));
        assert!(!looks_like_secret_text("meeting notes at 3pm"));
        assert!(!looks_like_secret_text("-----BEGIN CERTIFICATE-----\nabc"));
    }

    #[test]
    fn clipboard_sensitivity_probe_does_not_panic() {
        let _ = is_clipboard_sensitive();
    }
}
