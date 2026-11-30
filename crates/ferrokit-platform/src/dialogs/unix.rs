// SPDX-License-Identifier: MIT OR Apache-2.0
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use crate::dialogs::{DialogIcon, FileFilter, MessageBoxButtons, MessageBoxResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogTool {
    Zenity,
    Kdialog,
}

fn find_executable(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if let Ok(meta) = std::fs::metadata(&candidate)
            && meta.is_file()
            && (meta.permissions().mode() & 0o111) != 0
        {
            return Some(candidate);
        }
    }
    None
}

fn detect_dialog_tool() -> Option<(DialogTool, PathBuf)> {
    if let Some(path) = find_executable("zenity") {
        return Some((DialogTool::Zenity, path));
    }
    if let Some(path) = find_executable("kdialog") {
        return Some((DialogTool::Kdialog, path));
    }
    None
}

fn zenity_file_filter_arg(filter: &FileFilter) -> Option<String> {
    let patterns: Vec<&str> = filter
        .patterns
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    if patterns.is_empty() {
        return None;
    }
    let desc = if filter.description.trim().is_empty() {
        "Files"
    } else {
        filter.description.trim()
    };
    Some(format!("--file-filter={desc} | {}", patterns.join(" ")))
}

fn kdialog_filter_arg(filter: &FileFilter) -> Option<String> {
    let patterns: Vec<&str> = filter
        .patterns
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    if patterns.is_empty() {
        return None;
    }
    let desc = if filter.description.trim().is_empty() {
        "Files"
    } else {
        filter.description.trim()
    };
    Some(format!("{desc} ({})", patterns.join(" ")))
}

fn build_zenity_message_args(
    title: &str,
    message: &str,
    icon: DialogIcon,
    buttons: MessageBoxButtons,
) -> Vec<String> {
    let mut args = Vec::new();
    match buttons {
        MessageBoxButtons::Ok => {
            let mode = match icon {
                DialogIcon::Warning => "--warning",
                DialogIcon::Error => "--error",
                DialogIcon::Info | DialogIcon::Question => "--info",
            };
            args.push(mode.into());
        }
        MessageBoxButtons::OkCancel | MessageBoxButtons::YesNo => {
            args.push("--question".into());
        }
    }
    if !title.is_empty() {
        args.push(format!("--title={title}"));
    }
    args.push(format!("--text={message}"));
    args
}

fn build_kdialog_message_args(
    title: &str,
    message: &str,
    icon: DialogIcon,
    buttons: MessageBoxButtons,
) -> Vec<String> {
    let mut args = Vec::new();
    match buttons {
        MessageBoxButtons::Ok => {
            let mode = match icon {
                DialogIcon::Error => "--error",
                DialogIcon::Warning => "--sorry",
                DialogIcon::Info | DialogIcon::Question => "--msgbox",
            };
            args.push(mode.into());
        }
        MessageBoxButtons::OkCancel => {
            args.push("--warningcontinuecancel".into());
        }
        MessageBoxButtons::YesNo => {
            args.push("--yesno".into());
        }
    }
    args.push(message.into());
    if !title.is_empty() {
        args.push("--title".into());
        args.push(title.into());
    }
    args
}

fn build_zenity_file_args(
    title: &str,
    initial_path: &str,
    filter: Option<&FileFilter>,
    multiple: bool,
    save: bool,
    directory: bool,
) -> Vec<String> {
    let mut args = vec!["--file-selection".into()];
    if !title.is_empty() {
        args.push(format!("--title={title}"));
    }
    if !initial_path.trim().is_empty() {
        args.push(format!("--filename={initial_path}"));
    }
    if multiple {
        args.push("--multiple".into());
        args.push("--separator=\n".into());
    }
    if save {
        args.push("--save".into());
        args.push("--confirm-overwrite".into());
    }
    if directory {
        args.push("--directory".into());
    }
    if !directory && let Some(filter_arg) = filter.and_then(zenity_file_filter_arg) {
        args.push(filter_arg);
    }
    args
}

fn build_kdialog_file_args(
    title: &str,
    initial_path: &str,
    filter: Option<&FileFilter>,
    multiple: bool,
    save: bool,
    directory: bool,
) -> Vec<String> {
    let mut args = Vec::new();
    if directory {
        args.push("--getexistingdirectory".into());
    } else if save {
        args.push("--getsavefilename".into());
    } else {
        args.push("--getopenfilename".into());
    }
    if multiple {
        args.push("--multiple".into());
        args.push("--separate-output".into());
    }
    args.push(if initial_path.trim().is_empty() {
        ".".into()
    } else {
        initial_path.into()
    });
    if !directory && let Some(filter_arg) = filter.and_then(kdialog_filter_arg) {
        args.push(filter_arg);
    }
    if !title.is_empty() {
        args.push("--title".into());
        args.push(title.into());
    }
    args
}

fn map_message_status(buttons: MessageBoxButtons, success: bool) -> MessageBoxResult {
    match buttons {
        MessageBoxButtons::Ok => MessageBoxResult::Ok,
        MessageBoxButtons::OkCancel => {
            if success {
                MessageBoxResult::Ok
            } else {
                MessageBoxResult::Cancel
            }
        }
        MessageBoxButtons::YesNo => {
            if success {
                MessageBoxResult::Yes
            } else {
                MessageBoxResult::No
            }
        }
    }
}

fn parse_single_path(stdout: &[u8]) -> Option<PathBuf> {
    let text = String::from_utf8_lossy(stdout);
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

fn parse_multi_paths(stdout: &[u8]) -> Option<Vec<PathBuf>> {
    let text = String::from_utf8_lossy(stdout);
    let paths: Vec<PathBuf> = text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect();
    if paths.is_empty() { None } else { Some(paths) }
}

fn run_file_picker(
    title: &str,
    initial_path: &str,
    filter: Option<&FileFilter>,
    multiple: bool,
    save: bool,
    directory: bool,
) -> Option<Vec<u8>> {
    let (tool, exe) = detect_dialog_tool()?;
    let args = match tool {
        DialogTool::Zenity => {
            build_zenity_file_args(title, initial_path, filter, multiple, save, directory)
        }
        DialogTool::Kdialog => {
            build_kdialog_file_args(title, initial_path, filter, multiple, save, directory)
        }
    };
    let output = Command::new(exe).args(&args).output().ok()?;
    if output.status.success() {
        Some(output.stdout)
    } else {
        None
    }
}

pub(super) fn message_box(
    title: &str,
    message: &str,
    icon: DialogIcon,
    buttons: MessageBoxButtons,
) -> MessageBoxResult {
    let Some((tool, exe)) = detect_dialog_tool() else {
        return map_message_status(buttons, matches!(buttons, MessageBoxButtons::Ok));
    };
    let args = match tool {
        DialogTool::Zenity => build_zenity_message_args(title, message, icon, buttons),
        DialogTool::Kdialog => build_kdialog_message_args(title, message, icon, buttons),
    };
    let success = Command::new(exe)
        .args(&args)
        .status()
        .is_ok_and(|status| status.success());
    map_message_status(buttons, success)
}

pub(super) fn open_file(
    title: &str,
    initial_path: &str,
    filter: Option<&FileFilter>,
) -> Option<PathBuf> {
    let stdout = run_file_picker(title, initial_path, filter, false, false, false)?;
    parse_single_path(&stdout)
}

pub(super) fn open_files(
    title: &str,
    initial_path: &str,
    filter: Option<&FileFilter>,
) -> Option<Vec<PathBuf>> {
    let stdout = run_file_picker(title, initial_path, filter, true, false, false)?;
    parse_multi_paths(&stdout)
}

pub(super) fn save_file(
    title: &str,
    initial_path: &str,
    filter: Option<&FileFilter>,
) -> Option<PathBuf> {
    let stdout = run_file_picker(title, initial_path, filter, false, true, false)?;
    parse_single_path(&stdout)
}

pub(super) fn select_folder(title: &str, initial_path: &str) -> Option<PathBuf> {
    let stdout = run_file_picker(title, initial_path, None, false, false, true)?;
    parse_single_path(&stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zenity_and_kdialog_filter_formatting() {
        let filter = FileFilter {
            patterns: vec!["*.png".into(), " *.jpg ".into(), "".into()],
            description: "Images".into(),
        };
        assert_eq!(
            zenity_file_filter_arg(&filter).as_deref(),
            Some("--file-filter=Images | *.png *.jpg")
        );
        assert_eq!(
            kdialog_filter_arg(&filter).as_deref(),
            Some("Images (*.png *.jpg)")
        );
    }

    #[test]
    fn zenity_file_args_include_expected_flags() {
        let filter = FileFilter {
            patterns: vec!["*.txt".into()],
            description: "Text".into(),
        };
        assert_eq!(
            build_zenity_file_args("Open", "/tmp", Some(&filter), true, false, false),
            vec![
                "--file-selection",
                "--title=Open",
                "--filename=/tmp",
                "--multiple",
                "--separator=\n",
                "--file-filter=Text | *.txt",
            ]
        );
        assert_eq!(
            build_zenity_file_args("Save", "/tmp/a.txt", None, false, true, false),
            vec![
                "--file-selection",
                "--title=Save",
                "--filename=/tmp/a.txt",
                "--save",
                "--confirm-overwrite",
            ]
        );
        assert_eq!(
            build_zenity_file_args("Dir", "", None, false, false, true),
            vec!["--file-selection", "--title=Dir", "--directory"]
        );
    }

    #[test]
    fn kdialog_args_and_output_parsing() {
        assert_eq!(
            build_kdialog_message_args(
                "Warn",
                "Proceed?",
                DialogIcon::Warning,
                MessageBoxButtons::YesNo
            ),
            vec!["--yesno", "Proceed?", "--title", "Warn"]
        );
        assert_eq!(
            parse_single_path(b"/tmp/foo bar.txt\n"),
            Some(PathBuf::from("/tmp/foo bar.txt"))
        );
        assert_eq!(parse_single_path(b"\n"), None);
        assert_eq!(
            parse_multi_paths(b"/tmp/a.txt\n/tmp/b.txt\n"),
            Some(vec![
                PathBuf::from("/tmp/a.txt"),
                PathBuf::from("/tmp/b.txt")
            ])
        );
    }
}
