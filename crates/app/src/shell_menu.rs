//! Windows 资源管理器右键菜单集成（「上传到远程」）。
//!
//! 在 HKCU 下注册一个静态 verb：右键任意文件系统对象（文件、文件夹、以及
//! 文件+文件夹的混合多选）都会出现「上传到远程（RCGUI）」。命令行是
//! `<exe> --upload -- "%1"`：Explorer 在 `MultiSelectModel=Player` 下对同一
//! 选择的调用分布随系统版本而异（可能一次带全部路径，也可能逐项启动进程），
//! 所以命令行解析把 `--upload` 后的每个参数都当独立路径收进同一次上传会话。
//!
//! 规则：
//! - 只写 `HKCU\Software\Classes`，不碰 HKCR/HKLM，不需要提权；
//! - 只删除自己注册的这个键（`RCGUIUpload`），卸载是幂等的；
//! - 注册/移除后调用 `SHChangeNotify(SHCNE_ASSOCCHANGED)`，资源管理器
//!   不用重启就能看到新菜单；
//! - 显示文字按注册当时的界面语言写死进注册表：切换语言后要重新注册一次
//!   才会更新（界面上有说明）。

use std::path::{Path, PathBuf};

/// verb 键路径（相对 HKCU）。`AllFileSystemObjects` 同时覆盖文件与文件系统目录，
/// 混合多选时 Explorer 用的正是这个类；无需再向 `*` 与 `Directory` 重复注册。
const VERB_PATH: &str = r"Software\Classes\AllFileSystemObjects\shell\RCGUIUpload";
/// verb 键名（`VERB_PATH` 的最后一段），卸载与状态判断都要用。
const VERB_NAME: &str = "RCGUIUpload";
/// shell 键路径（相对 HKCU），verb 的父键。
const SHELL_PATH: &str = r"Software\Classes\AllFileSystemObjects\shell";
/// verb 在命令行里的标志参数。必须与 main() 的解析保持一致。
pub const UPLOAD_FLAG: &str = "--upload";

/// 本 verb 的当前注册状态（给设置页显示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// 没有注册（键不存在）
    NotRegistered,
    /// command 指向本程序（路径按 Windows 规则大小写不敏感比较）
    Ours,
    /// command 指向别的位置（另一份副本 / 旧目录 / 旧 exe）
    Other(PathBuf),
    /// 键在但 command 读不出来（被手工改过或写坏了）
    Broken,
}

/// 当前运行的 exe 的绝对路径。
fn current_exe() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .map(|p| normalize(&p))
        .filter(|p| !p.as_os_str().is_empty())
}

/// 规范化路径用于比较：去掉 `\\?\` 前缀（canonicalize 在 Windows 会加上它），
/// 统成正斜杠——注册表里写的和 current_exe 给出的形态未必一致。
fn normalize(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    s.replace('/', "\\").to_lowercase().into()
}

/// 从 command 值里取 exe 路径：`"C:\path\rcgui.exe" --upload -- "%1"` →
/// `C:\path\rcgui.exe`。没有引号时取到第一个空格前（这种情况本来就不该出现，
/// 只是为了让状态判断别 panic）。
fn exe_from_command(cmd: &str) -> PathBuf {
    let cmd = cmd.trim();
    if let Some(rest) = cmd.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return PathBuf::from(&rest[..end]);
        }
    }
    cmd.split_whitespace()
        .next()
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// verb 的显示文字（按当前界面语言）。注册后写死在注册表里。
fn display_name() -> String {
    rcgui_i18n::t("上传到远程（RCGUI）").to_string()
}

/// command 值的完整形态。`--` 之后的 `%1` 由 Explorer 替换成选中项；
/// 程序侧把 `--upload` 后所有参数都当路径（见模块注释）。
fn command_value(exe: &Path) -> String {
    format!("\"{}\" {} -- \"%1\"", exe.display(), UPLOAD_FLAG)
}

/// 注册（幂等：重复调用覆盖为自己的最新路径）。返回写入的 exe 路径。
pub fn register() -> anyhow::Result<PathBuf> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
    use winreg::RegKey;
    let exe = current_exe().ok_or_else(|| anyhow::anyhow!("无法确定本程序的 exe 路径"))?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    // 用 create_subkey 而非 open_subkey：首次注册时 AllFileSystemObjects\shell
    // 可能不存在（新用户或干净注册表），open 会报 os error 2，而 create 自动
    // 创建缺失的父键链。已存在时 create_subkey 等价于打开，幂等。
    let (shell, _) = hkcu
        .create_subkey_with_flags(SHELL_PATH, KEY_READ | KEY_WRITE)
        .map_err(|e| anyhow::anyhow!("无法打开或创建注册表 {SHELL_PATH}：{e}"))?;
    let (verb, _) = shell.create_subkey(VERB_NAME)?;
    verb.set_value("", &display_name())?;
    verb.set_value("Icon", &format!("\"{}\",0", exe.display()))?;
    verb.set_value("MultiSelectModel", &"Player".to_string())?;
    // 不是默认动词：双击/回车永远不该触发"上传"
    verb.set_value("NeverDefault", &String::new())?;
    let (cmd, _) = verb.create_subkey("command")?;
    cmd.set_value("", &command_value(&exe))?;
    notify_shell();
    Ok(exe)
}

/// 移除注册（幂等：键不存在也是成功）。
pub fn unregister() -> anyhow::Result<()> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_WRITE};
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let shell = hkcu
        .open_subkey_with_flags(SHELL_PATH, KEY_WRITE)
        .map_err(|e| anyhow::anyhow!("无法打开注册表 {SHELL_PATH}：{e}"))?;
    // 先删 command 子键，再删 verb 键本身；删除有子键的键会被系统拒绝。
    if let Ok(verb) = shell.open_subkey_with_flags(VERB_NAME, KEY_WRITE) {
        let _ = verb.delete_subkey("command");
    }
    match shell.delete_subkey(VERB_NAME) {
        Ok(()) => {}
        // 不存在 = 已经移除，视为成功（幂等）
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(anyhow::anyhow!("无法删除注册表键：{e}")),
    }
    notify_shell();
    Ok(())
}

/// 当前注册状态。
pub fn status() -> Status {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(verb) = hkcu.open_subkey(VERB_PATH) else {
        return Status::NotRegistered;
    };
    let Ok(cmd_key) = verb.open_subkey("command") else {
        return Status::Broken;
    };
    let Ok(cmd) = cmd_key.get_value::<String, _>("") else {
        return Status::Broken;
    };
    let registered = exe_from_command(&cmd);
    if registered.as_os_str().is_empty() {
        return Status::Broken;
    }
    match current_exe() {
        Some(exe) if normalize(&exe) == normalize(&registered) => Status::Ours,
        _ => Status::Other(registered),
    }
}

/// 状态给界面看的一句话。
pub fn status_text() -> String {
    match status() {
        Status::NotRegistered => rcgui_i18n::t("未注册").to_string(),
        Status::Ours => rcgui_i18n::t("已注册（指向本程序）").to_string(),
        Status::Other(p) => rcgui_i18n::f(
            "已注册，但指向别的位置：{}（移动目录后请重新注册）",
            &[&p.display().to_string()],
        ),
        Status::Broken => rcgui_i18n::t("注册表项存在但不完整，建议移除后重新注册").to_string(),
    }
}

/// 让资源管理器立刻感知注册表变化，不用重启 Explorer。
fn notify_shell() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exe_from_command_handles_quoted_and_bare() {
        assert_eq!(
            exe_from_command(r#""C:\Program Files\RCGUI\rcgui.exe" --upload -- "%1""#),
            PathBuf::from(r"C:\Program Files\RCGUI\rcgui.exe")
        );
        assert_eq!(
            exe_from_command("C:\\tools\\rcgui.exe --upload"),
            PathBuf::from("C:\\tools\\rcgui.exe")
        );
        assert!(exe_from_command("").as_os_str().is_empty());
    }

    #[test]
    fn normalize_strips_prefix_and_lowercases() {
        assert_eq!(
            normalize(Path::new(r"\\?\C:\Apps\RCGUI\rcgui.exe")),
            normalize(Path::new(r"c:\apps\rcgui\RCGUI.EXE"))
        );
    }

    #[test]
    fn command_value_uses_the_upload_flag() {
        let v = command_value(Path::new(r"C:\x\rcgui.exe"));
        assert!(v.starts_with(r#""C:\x\rcgui.exe" --upload"#), "{v}");
        assert!(v.ends_with(r#""%1""#), "{v}");
    }
}
