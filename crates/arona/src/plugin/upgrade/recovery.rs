use super::{backup_path, dynamic};
use crate::plugin::manager::{PluginManager, PluginState};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

const JOURNAL: &str = ".arona-upgrade.json";

#[derive(Serialize, Deserialize)]
struct Record {
    id: String,
    old: PathBuf,
    new: PathBuf,
    testing: bool,
    #[serde(default)]
    resources: Option<[u8; 16]>,
}

pub(crate) struct Trial {
    root: PathBuf,
    record: Record,
    _lock: std::fs::File,
}

pub(crate) fn pending(root: &Path) -> bool {
    root.join(JOURNAL).exists()
}

impl Trial {
    fn open(root: &Path, record: Record) -> Result<Self, String> {
        for path in [&record.old, &record.new] {
            if !dynamic::is_plugin_library(path)
                || path.components().count() > 2
                || path
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)))
                || record.old.parent() != record.new.parent()
            {
                return Err("插件升级记录中的文件路径无效".into());
            }
            let parent = root.join(path.parent().unwrap());
            if parent.canonicalize().map_err(|err| err.to_string())?
                != root
                    .canonicalize()
                    .map_err(|err| err.to_string())?
                    .join(path.parent().unwrap())
            {
                return Err("升级目录已变更，请检查插件备份".into());
            }
        }
        let lock = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join(".arona-upgrade.lock"))
            .map_err(|err| err.to_string())?;
        lock.try_lock()
            .map_err(|err| format!("无法独占升级记录：{err}"))?;
        Ok(Self {
            root: root.to_owned(),
            record,
            _lock: lock,
        })
    }

    pub(super) fn prepare(root: &Path, id: &str, old: &Path, new: &Path) -> Result<Self, String> {
        let relative = |path: &Path| {
            path.strip_prefix(root)
                .map(Path::to_owned)
                .map_err(|err| err.to_string())
        };
        let trial = Self::open(
            root,
            Record {
                id: id.into(),
                old: relative(old)?,
                new: relative(new)?,
                testing: false,
                resources: (old.parent() != Some(root)).then(|| uuid::Uuid::new_v4().into_bytes()),
            },
        )?;
        if pending(root) || trial.backup().try_exists().map_err(|err| err.to_string())? {
            return Err("存在尚未清理的升级记录或备份".into());
        }
        if old != new && new.try_exists().map_err(|err| err.to_string())? {
            return Err(format!("目标文件已存在：{}", new.display()));
        }
        trial.save()?;
        Ok(trial)
    }

    fn save(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec(&self.record).map_err(|err| err.to_string())?;
        crate::config::atomic_write(&self.root.join(JOURNAL), &bytes).map_err(|err| err.to_string())
    }

    pub(super) fn backup(&self) -> PathBuf {
        backup_path(&self.root.join(&self.record.old))
    }

    pub(super) fn clear(&self) -> Result<(), String> {
        std::fs::remove_file(self.root.join(JOURNAL)).map_err(|err| err.to_string())
    }

    fn resource_backup(&self) -> Option<PathBuf> {
        let id = uuid::Uuid::from_bytes(self.record.resources?);
        let dir = self.record.old.parent()?;
        if dir.as_os_str().is_empty() {
            return None;
        }
        Some(self.root.join(dir).join(format!(".arona-resources-{id}")))
    }

    fn stage_resources(&self) -> std::io::Result<()> {
        let Some(saved) = self.resource_backup() else {
            return Ok(());
        };
        let dir = saved.parent().unwrap();
        let new = self.root.join(&self.record.new);
        let backup = self.backup();
        std::fs::create_dir(&saved)?;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path == saved
                || path == new
                || path == backup
                || entry.file_name() == "plugin.yml"
                || path.extension().is_some_and(|ext| ext == "failed")
            {
                continue;
            }
            std::fs::rename(&path, saved.join(entry.file_name()))?;
        }
        Ok(())
    }

    fn restore_resources(&self) -> std::io::Result<()> {
        let Some(saved) = self.resource_backup() else {
            return Ok(());
        };
        if !saved.try_exists()? {
            return Ok(());
        }
        if !saved.symlink_metadata()?.is_dir() {
            return Err(std::io::Error::other("插件资源备份目录无效"));
        }
        let dir = saved.parent().unwrap();
        for entry in std::fs::read_dir(&saved)? {
            let entry = entry?;
            let target = dir.join(entry.file_name());
            if target.try_exists()? {
                std::fs::rename(
                    &target,
                    dir.join(format!("{}.failed", uuid::Uuid::new_v4())),
                )?;
            }
            std::fs::rename(entry.path(), target)?;
        }
        std::fs::remove_dir(saved)
    }

    fn restore(&self) -> Result<(), String> {
        let new = self.root.join(&self.record.new);
        let old = self.root.join(&self.record.old);
        if !self.backup().is_file() {
            return Err("无法恢复旧版，插件备份缺失".into());
        }
        self.restore_resources()
            .map_err(|err| format!("恢复旧版资源失败：{err}"))?;
        if new.is_file() {
            let mut rejected = new.as_os_str().to_owned();
            rejected.push(format!(".{}.failed", uuid::Uuid::new_v4()));
            std::fs::rename(new, rejected).map_err(|err| format!("移开新版插件失败：{err}"))?;
        }
        std::fs::rename(self.backup(), old).map_err(|err| format!("恢复旧版插件失败：{err}"))?;
        self.clear()?;
        crate::runtime::log::warning(format!(
            "插件 {} 升级中断或启动失败，已恢复旧版",
            self.record.id
        ));
        Ok(())
    }

    pub(crate) fn begin(root: &Path) -> Result<Option<Self>, String> {
        let bytes = match std::fs::read(root.join(JOURNAL)) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.to_string()),
        };
        let mut trial = Self::open(
            root,
            serde_json::from_slice(&bytes).map_err(|err| err.to_string())?,
        )?;
        if std::fs::read(root.join(JOURNAL)).map_err(|err| err.to_string())? != bytes {
            return Err("升级记录已被另一进程修改，请稍后重试".into());
        }
        if !trial.backup().try_exists().map_err(|err| err.to_string())? {
            if !root.join(&trial.record.old).is_file() {
                return Err("升级备份和原插件均缺失".into());
            }
            trial.clear()?;
            return Ok(None);
        }
        if trial.record.testing || !root.join(&trial.record.new).is_file() {
            trial.restore()?;
            return Ok(None);
        }
        trial.record.testing = true;
        trial.save()?;
        if let Err(err) = trial.stage_resources() {
            crate::runtime::log::warning(format!("暂存旧插件资源失败：{err}"));
            trial.restore()?;
            return Ok(None);
        }
        Ok(Some(trial))
    }

    pub(crate) fn finish(self, manager: &PluginManager) -> Result<bool, String> {
        let new = self.root.join(&self.record.new);
        let loaded = manager.find(&self.record.id).is_some_and(|plugin| {
            plugin.library_path() == Some(new.as_path())
                && (plugin.state() == PluginState::Active
                    || (plugin.state() == PluginState::Disabled
                        && !manager.framework().gating().plugin_enabled(plugin.id())))
        });
        if !loaded {
            self.restore()?;
            return Ok(false);
        }
        self.commit()?;
        Ok(true)
    }

    fn commit(self) -> Result<(), String> {
        self.clear()?;
        if let Err(err) = std::fs::remove_file(self.backup()) {
            crate::runtime::log::warning(format!("清理旧插件失败，下次启动重试：{err}"));
        }
        if let Some(saved) = self.resource_backup()
            && let Err(err) = std::fs::remove_dir_all(&saved)
        {
            crate::runtime::log::warning(format!("清理旧资源 {} 失败：{err}", saved.display()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_resources_follow_the_version_that_survives_the_trial() {
        for success in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let dir = root.join("demo");
            std::fs::create_dir(&dir).unwrap();
            let old = dir.join(format!("a.{}", dynamic::library_extension()));
            let new = dir.join(format!("b.{}", dynamic::library_extension()));
            let resource = dir.join("lang");
            std::fs::create_dir(&resource).unwrap();
            std::fs::write(resource.join("text"), b"old").unwrap();
            std::fs::write(&old, b"old").unwrap();
            std::fs::write(dir.join("plugin.yml"), b"manifest").unwrap();
            let trial = Trial::prepare(root, "demo", &old, &new).unwrap();
            std::fs::rename(&old, trial.backup()).unwrap();
            std::fs::write(&new, b"new").unwrap();
            drop(trial);
            let trial = Trial::begin(root).unwrap().unwrap();
            assert!(dir.join("plugin.yml").is_file());
            assert!(!resource.exists());
            std::fs::create_dir(&resource).unwrap();
            std::fs::write(resource.join("text"), b"new").unwrap();
            if success {
                trial.commit().unwrap();
            } else {
                drop(trial);
                assert!(Trial::begin(root).unwrap().is_none());
            }
            let bytes = std::fs::read(if success { new } else { old }).unwrap();
            assert_eq!(bytes, std::fs::read(resource.join("text")).unwrap());
            assert!(!pending(root));
        }
    }

    #[test]
    fn interrupted_swaps_restore_the_original_before_discovery() {
        for installed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let path = root.join(format!("plugin.{}", dynamic::library_extension()));
            let neighbor = root.join(format!("neighbor.{}", dynamic::library_extension()));
            std::fs::write(&neighbor, b"other").unwrap();
            std::fs::write(&path, b"old").unwrap();
            let trial = Trial::prepare(root, "demo", &path, &path).unwrap();
            std::fs::rename(&path, trial.backup()).unwrap();
            drop(trial);
            if installed {
                std::fs::write(&path, b"new").unwrap();
                drop(Trial::begin(root).unwrap().unwrap());
            }
            assert!(Trial::begin(root).unwrap().is_none());
            assert_eq!(std::fs::read(&path).unwrap(), b"old");
            assert_eq!(std::fs::read(&neighbor).unwrap(), b"other");
            assert!(!pending(root));
        }
    }
}
