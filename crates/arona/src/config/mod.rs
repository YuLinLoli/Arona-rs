//! 配置（框架的 arona.yml + onebot.yml + 各插件的 config/<插件>/arona.yml）

pub mod arona;
pub mod onebot;
pub mod plugin_config;
pub mod settings;

use std::io::{self, Write};
use std::path::Path;

pub(crate) fn atomic_write(path: &Path, content: &[u8]) -> io::Result<()> {
    let target = match path.canonicalize() {
        Ok(target) => target,
        Err(err) if err.kind() == io::ErrorKind::NotFound => path.to_owned(),
        Err(err) => return Err(err),
    };
    let parent = target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    if let Ok(meta) = target.metadata() {
        if meta.permissions().readonly() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "目标文件只读",
            ));
        }
        staged.as_file().set_permissions(meta.permissions())?;
    }
    staged.write_all(content)?;
    staged.as_file().sync_all()?;
    staged.persist(&target).map_err(|err| err.error)?;
    #[cfg(unix)]
    if let Err(err) = std::fs::File::open(parent).and_then(|dir| dir.sync_all()) {
        crate::runtime::log::warning(format!(
            "{} 已替换，但目录同步失败：{err}",
            target.display()
        ));
    }
    Ok(())
}

pub(crate) fn save_yaml<T: serde::de::DeserializeOwned>(path: &Path, text: &str) -> io::Result<()> {
    serde_yaml::from_str::<T>(text)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    atomic_write(path, text.as_bytes())
}

pub(crate) fn backup_legacy(path: &Path, original: &str) -> Result<(), String> {
    let mut backup = path.as_os_str().to_owned();
    backup.push(".migration.bak");
    let mut backup = std::path::PathBuf::from(backup);
    if backup.try_exists().map_err(|err| err.to_string())? {
        if std::fs::read(&backup).is_ok_and(|saved| saved == original.as_bytes()) {
            return Ok(());
        }
        backup.set_extension(format!("{}.bak", uuid::Uuid::new_v4()));
    }
    atomic_write(&backup, original.as_bytes())
        .map_err(|err| format!("备份 {} 失败：{err}", path.display()))
}
