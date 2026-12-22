//! Which programs are Windows' own surfaces. The collector leaves them out and the
//! core hides those recorded before, so both sides read this one rule.

/// Windows' own surfaces are not applications the user works in, so they are
/// never recorded, and history recorded before is not shown. Start, Search, the
/// notification center, the touch keyboard and the lock screen are Windows'
/// system apps; quick settings, file pickers, the "open with" chooser and
/// sign-in prompts are shell hosts in System32.
pub fn is_system_component(path: &str) -> bool {
    const SHELL_HOSTS: [&str; 7] = [
        "shellhost.exe",
        "pickerhost.exe",
        "openwith.exe",
        "credentialuibroker.exe",
        "logonui.exe",
        "consent.exe",
        "smartscreen.exe",
    ];
    let path = path.replace('/', "\\").to_lowercase();
    path.contains(r"\windows\systemapps\")
        || path.rsplit_once('\\').is_some_and(|(folder, name)| {
            folder.ends_with(r"\windows\system32") && SHELL_HOSTS.contains(&name)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_own_surfaces_such_as_start_search_and_the_lock_screen_are_not_applications() {
        for shell in [
            r"C:\Windows\SystemApps\Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy\StartMenuExperienceHost.exe",
            r"C:\Windows\SystemApps\MicrosoftWindows.Client.CBS_cw5n1h2txyewy\SearchHost.exe",
            r"C:\Windows\SystemApps\Microsoft.LockApp_cw5n1h2txyewy\LockApp.exe",
            r"c:/windows/system32/ShellHost.exe",
            r"C:\Windows\System32\OpenWith.exe",
        ] {
            assert!(is_system_component(shell), "{shell}");
        }
        // Ordinary packaged and system applications are recorded.
        for application in [
            r"C:\Program Files\WindowsApps\Vendor.App_1.0.0.0_x64__abc\App.exe",
            r"C:\Windows\ImmersiveControlPanel\SystemSettings.exe",
            r"C:\Windows\System32\notepad.exe",
            r"C:\Windows\explorer.exe",
            r"D:\Tools\System32\ShellHost.exe",
        ] {
            assert!(!is_system_component(application), "{application}");
        }
    }
}
