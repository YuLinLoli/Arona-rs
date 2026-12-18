//! 校验待安装的插件，暂存并替换动态库，然后请求核心正常退出并重启。

use crate::plugin::{dynamic, manager::PluginManager};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tempfile::TempPath;
mod recovery;
pub(crate) use recovery::Trial;
pub(super) use recovery::pending;

/// 「收尾后重启」标记。
static RESTART: AtomicBool = AtomicBool::new(false);

/// 请求「收尾后重启」（升级插件用）
pub fn request_restart() {
    RESTART.store(true, Ordering::SeqCst);
}

/// 核心在托盘事件循环和关闭流程中检查重启请求。
pub fn restart_requested() -> bool {
    RESTART.load(Ordering::SeqCst)
}

/// 替换已登记插件的动态库。所有可能失败的换文件步骤完成后才停用旧插件。
pub fn upgrade_plugin(plugin_id: &str, new_library: &Path) -> Result<(), String> {
    change_plugin(Some(plugin_id), new_library)
}

/// 按插件声明的 ID 安装到 `plugins/<id>/`，成功后由 [`request_restart`] 请求重启。
pub fn install_plugin(new_library: &Path) -> Result<(), String> {
    change_plugin(None, new_library)
}

fn change_plugin(upgrade: Option<&str>, source: &Path) -> Result<(), String> {
    static CHANGE: Mutex<()> = Mutex::new(());
    let _guard = CHANGE
        .try_lock()
        .map_err(|_| "另一项插件更新正在进行或已中断")?;
    if restart_requested() {
        return Err("插件已更新，请等待框架重启".into());
    }
    if !source.is_file() || !dynamic::is_plugin_library(source) {
        return Err(format!(
            "请选择可加载的 .{} 插件文件",
            dynamic::library_extension()
        ));
    }
    let name = source.file_name().ok_or("无法读取插件文件名")?;
    let root = crate::runtime::paths::plugins_dir();
    if recovery::pending(&root) {
        return Err("上次升级尚未完成验证，请重启后再试".into());
    }
    // 检查的字节就是之后发布的字节。暂存文件的扩展名不会被 discover 扫到。
    let stage = tempfile::Builder::new()
        .suffix(".pending")
        .tempfile_in(&root)
        .map_err(|err| format!("无法创建暂存文件：{err}"))?
        .into_temp_path();
    std::fs::copy(source, &stage).map_err(|err| format!("复制插件失败：{err}"))?;
    let id = dynamic::inspect_id(&stage)?;
    match upgrade {
        Some(expected) => replace_installed(expected, &id, source, name, stage, &root)?,
        None => install_new(&id, name, stage, &root)?,
    }
    crate::runtime::log::info_green(format!("插件「{id}」的新文件已就位，正在重启框架"));
    request_restart();
    Ok(())
}

fn replace_installed(
    expected: &str,
    id: &str,
    source: &Path,
    name: &OsStr,
    stage: TempPath,
    root: &Path,
) -> Result<(), String> {
    let manager = PluginManager::global();
    let plugin = manager
        .find(expected)
        .ok_or_else(|| format!("没找到插件「{expected}」"))?;
    if id != plugin.id() {
        return Err(format!("所选文件属于「{id}」，当前升级的是「{expected}」"));
    }
    let old = plugin.library_path().ok_or("内置插件不能通过文件升级")?;
    if old.canonicalize().map_err(|err| err.to_string())?
        == source.canonicalize().map_err(|err| err.to_string())?
    {
        return Err("选中的是当前已安装的插件文件".into());
    }
    let dir = old.parent().ok_or("插件文件缺少父目录")?;
    let target = dir.join(name);
    let flat = dir == root;
    if !flat
        && manager.snapshot().iter().any(|other| {
            other.id() != plugin.id() && other.library_path().and_then(|p| p.parent()) == Some(dir)
        })
    {
        return Err("多个已加载插件共用此目录，请先将插件分目录存放".into());
    }
    let trial = Trial::prepare(root, id, old, &target)?;
    if let Err(err) = replace_library(old, &target, stage) {
        if old.is_file() && !trial.backup().exists() {
            trial.clear()?;
        }
        return Err(err);
    }
    if plugin.state().is_running() {
        manager.disable(&plugin);
    }
    Ok(())
}

fn install_new(id: &str, name: &OsStr, stage: TempPath, root: &Path) -> Result<(), String> {
    if PluginManager::global().find(id).is_some() {
        return Err(format!("插件「{id}」已安装，请在详情页选择升级插件"));
    }
    if Path::new(id).file_name() != Some(OsStr::new(id))
        || id.contains(['/', '\\', ':'])
        || id.trim().is_empty()
        || id.ends_with(['.', ' '])
    {
        return Err(format!("插件 ID 不能用作目录名：{id:?}"));
    }
    let dir = root.join(id);
    std::fs::create_dir_all(&dir).map_err(|err| format!("创建插件目录失败：{err}"))?;
    let resolved_root = root.canonicalize().map_err(|err| err.to_string())?;
    if dir.canonicalize().map_err(|err| err.to_string())? != resolved_root.join(id) {
        return Err("安装目录指向其他位置".into());
    }
    for entry in dir.read_dir().map_err(|err| err.to_string())? {
        if dynamic::is_plugin_library(&entry.map_err(|err| err.to_string())?.path()) {
            return Err(format!("目录 {} 已有插件文件", dir.display()));
        }
    }
    stage
        .persist_noclobber(dir.join(name))
        .map_err(|err| format!("安装插件失败：{err}"))?;
    Ok(())
}

fn backup_path(old: &Path) -> PathBuf {
    let mut name = old.as_os_str().to_owned();
    name.push(".bak");
    PathBuf::from(name)
}

fn replace_library(old: &Path, target: &Path, stage: TempPath) -> Result<PathBuf, String> {
    let backup = backup_path(old);
    if backup.try_exists().map_err(|err| err.to_string())? {
        return Err(format!("上次升级的备份仍在 {}", backup.display()));
    }
    std::fs::rename(old, &backup).map_err(|err| format!("改名旧插件失败：{err}"))?;
    if let Err(err) = stage.persist_noclobber(target) {
        std::fs::rename(&backup, old).map_err(|restore| {
            format!(
                "写入新插件失败：{err}。恢复旧文件失败：{restore}，备份在 {}",
                backup.display()
            )
        })?;
        return Err(format!("写入新插件失败，已恢复旧文件：{err}"));
    }
    Ok(backup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_replacement_preserves_both_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.dll");
        let occupied = dir.path().join("other.dll");
        std::fs::write(&old, b"installed").unwrap();
        std::fs::write(&occupied, b"unrelated").unwrap();
        let stage = tempfile::NamedTempFile::new_in(dir.path())
            .unwrap()
            .into_temp_path();
        std::fs::write(&stage, b"new").unwrap();
        assert!(replace_library(&old, &occupied, stage).is_err());
        assert_eq!(std::fs::read(old).unwrap(), b"installed");
        assert_eq!(std::fs::read(occupied).unwrap(), b"unrelated");
        assert_eq!(dir.path().read_dir().unwrap().count(), 2);
    }
}
