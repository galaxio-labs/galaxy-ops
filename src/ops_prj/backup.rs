//! 现场态备份与还原。
//!
//! 备份选取来自两级声明（见 `docs/design/prj-backup-restore.md` §4）：
//! **系统侧** `sys-prj.yml: backup` 说清“哪些路径、丢了什么代价”，
//! **项目侧** `ops-prj.yml: backup.{target,keep,systems}` 说清“落到哪、留几份、收哪些”。
//!
//! 三条设计约束（与本模块直接相关）：
//! 1. **秘密显性**：含私钥/凭据的条目点名，并提示离机保管。
//! 2. **原子**：还原先解到临时目录，再合并回现场；中途失败不会留下半截目标。
//! 3. **没声明就保守**：不在 `backup` 里的路径不收；也不删（收与删是两件事）。

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Component, Path, PathBuf};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::const_vars::SYS_PRJ_CONF_FILE_V2;
use crate::error::{MainError, MainReason};
use crate::ops_prj::prelude::*;
use crate::ops_prj::project::OpsProject;
use crate::project::expand_process_env;
use crate::system::SysConf;
use crate::system::pack::{compile_path_patterns, path_matches};

/// 系统级归档内嵌的清单路径（保留名，不会被合并回现场）。
const BACKUP_MANIFEST_PATH: &str = ".gops-backup-manifest.json";
const BACKUP_MANIFEST_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupManifest {
    version: u32,
    entries: Vec<BackupManifestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupManifestEntry {
    path: String,
    size: u64,
    sha256: String,
}

/// 备份里的一个条目（相对**项目根**的路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    /// 内容里出现 `PRIVATE KEY` —— 提示离机保管
    pub secret: bool,
}

/// 一次备份的结果。
#[derive(Debug, Clone, Default)]
pub struct BackupReport {
    pub archive: PathBuf,
    pub entries: Vec<BackupEntry>,
    /// 因超过 `keep` 被清掉的旧份
    pub pruned: Vec<PathBuf>,
}

impl BackupReport {
    pub fn secret_entries(&self) -> impl Iterator<Item = &BackupEntry> {
        self.entries.iter().filter(|e| e.secret)
    }
    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().map(|e| e.size).sum()
    }
}

/// 一个已解析好的系统选取：系统名 + 要收的模式（include 与 exclude 各自编译好）。
#[derive(Debug, Clone)]
pub struct ResolvedSystem {
    pub name: String,
    pub include: Vec<glob::Pattern>,
    pub exclude: Vec<glob::Pattern>,
}

/// 还原结果。
#[derive(Debug, Clone, Default)]
pub struct RestoreReport {
    pub root: PathBuf,
    pub entries: Vec<String>,
    pub dry_run: bool,
}

/// `gops sys backup`：按**当前系统** `sys-prj.yml: backup` 收集现场态。
///
/// 与 `prj backup` 的差异：归档条目是**系统根相对路径**（不带系统名前缀），
/// 默认落点在系统目录上一级（`../<系统目录名>-backup-<时间戳>.tar.gz`），
/// 可直接用 `gops sys restore` 合并回同一系统目录。
pub fn backup_system_root(
    sys_root: &Path,
    output: Option<&Path>,
    keep: usize,
) -> MainResult<BackupReport> {
    let conf_file = sys_root.join(SYS_PRJ_CONF_FILE_V2);
    let conf = SysConf::load_conf(&conf_file)
        .source_resource()
        .with(&conf_file)?;
    let include = compile_path_patterns(conf.backup(), "backup")?;
    if include.is_empty() {
        return Err(MainReason::logic_detail(format!(
            "{} 没有声明 `backup:`，无法备份；先列出要收的路径",
            conf_file.display()
        )));
    }

    let sys_name = sys_root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("system");
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let default_dir = sys_root.parent().unwrap_or(sys_root);
    // 相对输出路径按系统根解析（CLI 的 cwd 就是系统根）；`../...` 可以正常落到外部。
    let archive = match output {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => sys_root.join(path),
        None => default_dir.join(format!("{sys_name}-backup-{ts}.tar.gz")),
    };
    let archive = normalize_lexical(&archive);
    let out_dir = archive
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure_path(out_dir).source_resource().with(out_dir)?;
    ensure_archive_outside_system(sys_root, &archive)?;

    // 先收集匹配，再创建归档文件：即使输出位于系统目录内也不会把自己打包进去（且下方已拒绝）。
    let rels = collect_matching(sys_root, &include, &[])?;
    if rels.is_empty() {
        return Err(MainReason::logic_detail(format!(
            "{} 的 `backup:` 声明没有命中任何文件；检查 sys-prj.yml: backup",
            conf_file.display()
        )));
    }

    // 先写同目录临时文件 + fsync + rename；失败不留半截归档。
    let tmp_archive = temp_archive_path(&archive)?;
    let (entries, skipped) = match write_system_archive(&tmp_archive, sys_root, &rels) {
        Ok(v) => v,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_archive);
            return Err(err);
        }
    };
    if entries.is_empty() {
        let _ = std::fs::remove_file(&tmp_archive);
        return Err(MainReason::logic_detail(format!(
            "{} 的 `backup:` 命中文件在备份期间全部消失，未生成归档",
            conf_file.display()
        )));
    }
    if skipped > 0 {
        println!("提示：跳过 {skipped} 个备份期间消失的瞬态文件");
    }
    rename_temp_archive(&tmp_archive, &archive)?;
    let pruned = prune_prefixed(&archive, &format!("{sys_name}-backup-"), keep)?;
    Ok(BackupReport {
        archive,
        entries,
        pruned,
    })
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn ensure_archive_outside_system(sys_root: &Path, archive: &Path) -> MainResult<()> {
    let root = std::fs::canonicalize(sys_root)
        .source_resource()
        .with(sys_root)?;
    let parent = archive
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent_canon = std::fs::canonicalize(parent)
        .source_resource()
        .with(parent)?;
    let mut inside = parent_canon.starts_with(&root);
    if let Ok(meta) = std::fs::symlink_metadata(archive) {
        if meta.file_type().is_symlink() {
            return Err(MainReason::logic_detail(format!(
                "输出归档路径不能是符号链接：{}",
                archive.display()
            )));
        }
        let file_canon = std::fs::canonicalize(archive)
            .source_resource()
            .with(archive)?;
        inside = inside || file_canon.starts_with(&root);
    }
    if inside {
        return Err(MainReason::logic_detail(format!(
            "备份归档不能落在系统目录内：{}（会把归档自己收进去；用 ../<name>.tar.gz 或外部目录）",
            archive.display()
        )));
    }
    Ok(())
}

/// 创建归档文件；含私钥/凭据的备份只对属主可读（0600）。
pub(crate) fn create_archive_file(path: &Path) -> MainResult<File> {
    let file = File::create(path).source_resource().with(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .source_resource()
            .with(path)?;
    }
    Ok(file)
}

/// 归档的同目录临时路径：先写临时文件、fsync，再 `rename` 到目标，失败不留半截。
pub(crate) fn temp_archive_path(archive: &Path) -> MainResult<PathBuf> {
    let out_dir = archive
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let file_name = archive
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("backup.tar.gz");
    Ok(out_dir.join(format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
    )))
}

pub(crate) fn rename_temp_archive(tmp: &Path, archive: &Path) -> MainResult<()> {
    if let Err(err) = std::fs::rename(tmp, archive) {
        let _ = std::fs::remove_file(tmp);
        return Err(MainReason::logic_detail(format!(
            "rename {} -> {} failed: {err}",
            tmp.display(),
            archive.display()
        )));
    }
    Ok(())
}

/// 结束 tar/gzip 写入并 fsync；调用方再 `rename` 到最终目标。
pub(crate) fn finish_archive(tar: tar::Builder<GzEncoder<File>>) -> MainResult<()> {
    let encoder = tar
        .into_inner()
        .map_err(|err| MainReason::logic_detail(format!("tar finish failed: {err}")))?;
    let file = encoder
        .finish()
        .map_err(|err| MainReason::logic_detail(format!("gzip finish failed: {err}")))?;
    file.sync_all()
        .map_err(|err| MainReason::logic_detail(format!("fsync backup archive failed: {err}")))?;
    Ok(())
}

/// 写入系统级归档；清单按**实际写入**的条目生成（跳过备份期间消失的瞬态文件）。
///
/// 返回 `(实际写入的条目, 跳过数量)`；`entries` 用于结果报告。
fn write_system_archive(
    tmp_archive: &Path,
    sys_root: &Path,
    rels: &[PathBuf],
) -> MainResult<(Vec<BackupEntry>, usize)> {
    let file = create_archive_file(tmp_archive)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut tar = tar::Builder::new(encoder);
    let mut entries = Vec::with_capacity(rels.len());
    let mut skipped = 0usize;
    for rel in rels {
        let abs = sys_root.join(rel);
        let arc = rel.to_string_lossy().to_string();
        match append_backup_entry(&mut tar, &abs, &arc)? {
            Some(info) => entries.push(info),
            None => skipped += 1,
        }
    }
    let manifest = BackupManifest {
        version: BACKUP_MANIFEST_VERSION,
        entries: entries
            .iter()
            .map(|entry| BackupManifestEntry {
                path: entry.path.clone(),
                size: entry.size,
                sha256: entry.sha256.clone(),
            })
            .collect(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|err| MainReason::logic_detail(format!("serialize backup manifest: {err}")))?;
    let mut header = tar::Header::new_gnu();
    header.set_size(manifest_bytes.len() as u64);
    header.set_mode(0o600);
    tar.append_data(&mut header, BACKUP_MANIFEST_PATH, manifest_bytes.as_slice())
        .map_err(|err| MainReason::logic_detail(format!("tar add manifest: {err}")))?;
    finish_archive(tar)?;
    Ok((entries, skipped))
}

/// 项目侧声明解析出的单个系统选取（尚未编译成 glob）。
#[derive(Debug, Clone)]
struct SystemPlan {
    name: String,
    include: Vec<String>,
    exclude: Vec<String>,
}

impl OpsProject {
    /// `prj backup`：按项目/系统两级声明收集现场态，打成一个归档，并清理过期份。
    pub fn backup(&self) -> MainResult<BackupReport> {
        let root = self.paths().root();
        let (target, keep, sels) = self.backup_plan();
        let target = PathBuf::from(expand_process_env(&target.to_string()));

        let mut resolved = Vec::new();
        for sel in sels {
            let include = self.resolve_include(root, &sel.name, &sel.include)?;
            let exclude = compile_path_patterns(&sel.exclude, "backup.exclude")?;
            resolved.push(ResolvedSystem {
                name: sel.name,
                include,
                exclude,
            });
        }

        backup_systems(self.conf().name(), root, &resolved, &target, keep)
    }

    /// 解析备份计划：项目侧声明缺省时给保守默认（全系统、`<root>/.backup`）。
    fn backup_plan(&self) -> (String, usize, Vec<SystemPlan>) {
        let root = self.paths().root().to_path_buf();
        let all_systems = || -> Vec<SystemPlan> {
            self.conf()
                .sys_models()
                .iter()
                .map(|s| SystemPlan {
                    name: s.sys().name().clone(),
                    include: Vec::new(),
                    exclude: Vec::new(),
                })
                .collect()
        };
        match self.conf().backup() {
            Some(b) if !b.systems().is_empty() => {
                let sels = b
                    .systems()
                    .iter()
                    .map(|s| SystemPlan {
                        name: s.name().clone(),
                        include: s.include().clone(),
                        exclude: s.exclude().clone(),
                    })
                    .collect();
                (b.target().clone(), *b.keep(), sels)
            }
            Some(b) => (b.target().clone(), *b.keep(), all_systems()),
            None => (
                root.join(".backup").to_string_lossy().to_string(),
                10,
                all_systems(),
            ),
        }
    }

    /// 组装一个系统的 include 模式：系统声明的 backup 选取 + 项目现场增量。
    fn resolve_include(
        &self,
        root: &Path,
        sys_name: &str,
        extra: &[String],
    ) -> MainResult<Vec<glob::Pattern>> {
        let conf_file = root.join(sys_name).join(SYS_PRJ_CONF_FILE_V2);
        let mut raw = if conf_file.exists() {
            let conf = SysConf::load_conf(&conf_file).source_resource()?;
            // 只收 `backup:`（`contract` 走独立归档，**不并进**常规备份）。
            conf.backup().to_vec()
        } else {
            Vec::new()
        };
        raw.extend(extra.iter().cloned());
        compile_path_patterns(&raw, "backup")
    }
}

/// 收集并打包：把各系统里命中 `include` 且不命中 `exclude` 的文件收进归档。
///
/// 归档内路径形如 `<系统名>/<相对路径>`；落点在 `target/<项目名>-<时间戳>.tar.gz`。
pub fn backup_systems(
    project_name: &str,
    project_root: &Path,
    systems: &[ResolvedSystem],
    target: &Path,
    keep: usize,
) -> MainResult<BackupReport> {
    ensure_path(target).source_resource().with(target)?;
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let archive = target.join(format!("{project_name}-{ts}.tar.gz"));
    // 先写同目录临时文件 + fsync + rename；失败不留半截归档。
    let tmp_archive = temp_archive_path(&archive)?;
    let build = (|| -> MainResult<(Vec<BackupEntry>, usize)> {
        let file = create_archive_file(&tmp_archive)?;
        let encoder = GzEncoder::new(file, Compression::default());
        let mut tar = tar::Builder::new(encoder);

        let mut entries = Vec::new();
        let mut skipped = 0usize;
        for sys in systems {
            let sys_root = project_root.join(&sys.name);
            if !sys_root.is_dir() {
                println!("跳过 {}：未导入", sys.name);
                continue;
            }
            for rel in collect_matching(&sys_root, &sys.include, &sys.exclude)? {
                let abs = sys_root.join(&rel);
                let arc_name = format!("{}/{}", sys.name, rel.to_string_lossy());
                match append_backup_entry(&mut tar, &abs, &arc_name)? {
                    Some(info) => entries.push(info),
                    None => skipped += 1,
                }
            }
        }
        finish_archive(tar)?;
        Ok((entries, skipped))
    })();
    let (entries, skipped) = match build {
        Ok(v) => v,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_archive);
            return Err(err);
        }
    };
    if skipped > 0 {
        println!("提示：跳过 {skipped} 个备份期间消失的瞬态文件");
    }
    rename_temp_archive(&tmp_archive, &archive)?;

    let pruned = prune_prefixed(&archive, &format!("{project_name}-"), keep)?;
    Ok(BackupReport {
        archive,
        entries,
        pruned,
    })
}

/// 还原：把归档合并回现场目录（先解到临时目录，再覆盖）。
///
/// 归档条目形如 `<系统名>/<相对路径>`，合并落点为 `<project_root>/<条目路径>`。
pub fn restore(project_root: &Path, archive: &Path, dry_run: bool) -> MainResult<RestoreReport> {
    // 先打开归档：打不开就不建临时目录（否则会在现场留一个空的 .restore-tmp-*）
    let file = File::open(archive).source_resource().with(archive)?;

    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let tmp = project_root.join(format!(".restore-tmp-{ts}"));
    make_clean_path(&tmp).source_resource().with(&tmp)?;

    let mut ar = tar::Archive::new(GzDecoder::new(file));
    if let Err(e) = ar.unpack(&tmp) {
        // 解包失败：清掉半截临时目录，现场保持原样
        if let Err(re) = std::fs::remove_dir_all(&tmp) {
            println!("提示：临时目录未能删除 {}: {re}", tmp.display());
        }
        return Err(MainReason::logic_detail(format!(
            "解包失败（归档可能损坏）{}: {e}",
            archive.display()
        )));
    }

    // 新格式归档带 sha256 清单；校验失败不合并任何文件。旧归档无清单则保持兼容。
    let manifest_file = tmp.join(BACKUP_MANIFEST_PATH);
    if manifest_file.exists() {
        if let Err(err) = verify_backup_manifest(&tmp, &manifest_file) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(err);
        }
        if let Err(err) = std::fs::remove_file(&manifest_file) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(MainReason::logic_detail(format!("清理归档清单失败：{err}")));
        }
    }

    let mut entries = Vec::new();
    for top in std::fs::read_dir(&tmp).source_resource().with(&tmp)? {
        let top = top.source_resource()?;
        entries.push(top.file_name().to_string_lossy().to_string());
    }
    entries.sort();

    if !dry_run {
        for name in &entries {
            merge_copy(&tmp.join(name), &project_root.join(name))?;
        }
    }
    // 无论 dry-run 与否，临时目录都不留
    if let Err(e) = std::fs::remove_dir_all(&tmp) {
        println!("提示：临时目录未能删除 {}: {e}", tmp.display());
    }

    Ok(RestoreReport {
        root: project_root.to_path_buf(),
        entries,
        dry_run,
    })
}

/// 列出归档里的条目（相对路径），用于 `prj restore --list` / `sys restore --list`。
pub fn list_archive(archive: &Path) -> MainResult<Vec<String>> {
    let file = File::open(archive).source_resource().with(archive)?;
    let mut ar = tar::Archive::new(GzDecoder::new(file));
    let mut out = Vec::new();
    for e in ar.entries().source_resource().with(archive)? {
        let e = e.source_resource()?;
        if let Ok(p) = e.path() {
            let text = p.to_string_lossy().to_string();
            if text != BACKUP_MANIFEST_PATH {
                out.push(text);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// 校验归档内嵌清单：所有文件必须匹配 sha256/大小，且不能含清单外条目。
fn verify_backup_manifest(tmp: &Path, manifest_file: &Path) -> MainResult<()> {
    let text = std::fs::read_to_string(manifest_file)
        .source_resource()
        .with(manifest_file)?;
    let manifest: BackupManifest = serde_json::from_str(&text)
        .map_err(|err| MainReason::logic_detail(format!("解析备份清单失败：{err}")))?;
    if manifest.version != BACKUP_MANIFEST_VERSION {
        return Err(MainReason::logic_detail(format!(
            "不支持的备份清单版本：{}",
            manifest.version
        )));
    }
    let mut expected = BTreeSet::new();
    for entry in &manifest.entries {
        if !is_safe_relative(&entry.path) {
            return Err(MainReason::logic_detail(format!(
                "备份清单包含不安全路径：{}",
                entry.path
            )));
        }
        if !expected.insert(entry.path.clone()) {
            return Err(MainReason::logic_detail(format!(
                "备份清单包含重复条目：{}",
                entry.path
            )));
        }
        let abs = tmp.join(&entry.path);
        if std::fs::symlink_metadata(&abs).is_err() {
            return Err(MainReason::logic_detail(format!(
                "备份清单条目缺失：{}",
                entry.path
            )));
        }
        let info = entry_info(&entry.path, &abs)?;
        if info.size != entry.size || info.sha256 != entry.sha256 {
            return Err(MainReason::logic_detail(format!(
                "备份条目校验失败：{}（sha256/大小与清单不一致）",
                entry.path
            )));
        }
    }
    // 清单外文件不能一并还原（防止归档额外注入）。
    for entry in walkdir::WalkDir::new(tmp).into_iter() {
        let entry =
            entry.map_err(|e| MainReason::logic_detail(format!("walk restore temp: {e}")))?;
        let ft = entry.file_type();
        if !(ft.is_file() || ft.is_symlink()) {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(tmp)
            .map_err(|e| MainReason::logic_detail(format!("strip restore temp: {e}")))?;
        let rel_text = rel.to_string_lossy().to_string();
        if rel_text == BACKUP_MANIFEST_PATH {
            continue;
        }
        if !expected.contains(&rel_text) {
            return Err(MainReason::logic_detail(format!(
                "备份归档包含清单外条目：{rel_text}"
            )));
        }
    }
    Ok(())
}

fn is_safe_relative(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        return false;
    }
    candidate
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
}

/// 归档里 `path`（相对项目根的路径）在 `sys_root` 下对应的文件。
pub(crate) fn collect_matching(
    sys_root: &Path,
    include: &[glob::Pattern],
    exclude: &[glob::Pattern],
) -> MainResult<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(sys_root)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git")
    {
        let entry = entry.map_err(|e| MainReason::logic_detail(format!("walk dir failed: {e}")))?;
        let ft = entry.file_type();
        if !(ft.is_file() || ft.is_symlink()) {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(sys_root)
            .map_err(|e| MainReason::logic_detail(format!("strip prefix failed: {e}")))?;
        // `values` 是项目层客户值（由 git 纳管），不在系统目录里，也不是本备份的对象
        if rel.components().next().map(|c| c.as_os_str() == "values") == Some(true) {
            continue;
        }
        if path_matches(rel, include) && !path_matches(rel, exclude) {
            out.push(rel.to_path_buf());
        }
    }
    out.sort();
    Ok(out)
}

/// 私钥扫描只读文件头这么多字节（身份材料都很小；只提醒，不求穷尽）。
const SECRET_SCAN_CAP: usize = 1024 * 1024;

/// 一个条目的信息：**流式计算** sha256（不把整个文件读进内存），私钥只在文件头判。
/// 符号链接不算目标文件内容，而是对**链接目标字符串**取摘要（与 `same_bytes` 同口径）。
fn entry_info(arc_name: &str, abs: &Path) -> MainResult<BackupEntry> {
    entry_info_io(arc_name, abs).map_err(|err| io_failure(abs, &err))
}

/// 与 `entry_info` 同逻辑，但保留 `io::ErrorKind`，供备份写入路径区分「并发删除」。
fn entry_info_io(arc_name: &str, abs: &Path) -> std::io::Result<BackupEntry> {
    let meta = std::fs::symlink_metadata(abs)?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(abs)?;
        let bytes = target.to_string_lossy();
        return Ok(BackupEntry {
            path: arc_name.to_string(),
            size: 0,
            sha256: hex(&Sha256::digest(bytes.as_bytes())),
            secret: false,
        });
    }

    let mut f = File::open(abs)?;
    // 先读一段头部用于私钥扫描（连续一段，避免标记跨缓冲被切断），再流式哈希剩余部分
    let mut head = vec![0u8; SECRET_SCAN_CAP];
    let mut head_len = 0usize;
    while head_len < head.len() {
        let n = std::io::Read::read(&mut f, &mut head[head_len..])?;
        if n == 0 {
            break;
        }
        head_len += n;
    }
    head.truncate(head_len);
    let secret = looks_like_secret(&head);

    let mut hasher = Sha256::new();
    hasher.update(&head);
    let mut size = head_len as u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut f, &mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok(BackupEntry {
        path: arc_name.to_string(),
        size,
        sha256: hex(&hasher.finalize()),
        secret,
    })
}

fn io_failure(path: &Path, err: &std::io::Error) -> MainError {
    MainReason::resource_detail(format!("{}: {err}", path.display()))
}

fn is_not_found(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::NotFound
}

/// 只看内容里有没有私钥标记，不做精确格式判断 —— 目的是提醒，不是证明。
fn looks_like_secret(bytes: &[u8]) -> bool {
    bytes
        .windows(b"PRIVATE KEY".len())
        .any(|w| w == b"PRIVATE KEY")
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// 写入一个条目（文件 / 符号链接；目录不入归档，解包时按需创建），保留 `io::ErrorKind`。
fn append_entry_io<W: std::io::Write>(
    tar: &mut tar::Builder<W>,
    abs: &Path,
    name: &Path,
) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(abs)?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(abs)?;
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header
            .set_link_name(&target)
            .map_err(|e| std::io::Error::other(format!("set_link_name: {e}")))?;
        tar.append_data(&mut header, name, std::io::empty())?;
    } else {
        tar.append_path_with_name(abs, name)?;
    }
    Ok(())
}

/// 备份写入路径：文件在遍历后被并发删除（`ENOENT`）时返回 `Ok(false)` 跳过；
/// 其它错误照常失败。
pub(crate) fn append_entry_tolerant<W: std::io::Write>(
    tar: &mut tar::Builder<W>,
    abs: &Path,
    name: &Path,
) -> MainResult<bool> {
    match append_entry_io(tar, abs, name) {
        Ok(()) => Ok(true),
        Err(err) if is_not_found(&err) => Ok(false),
        Err(err) => Err(MainReason::logic_detail(format!(
            "tar add {}: {err}",
            name.display()
        ))),
    }
}

/// 备份写入路径：读条目信息并写入归档；期间文件消失（`ENOENT`）则返回 `Ok(None)` 跳过。
fn append_backup_entry<W: std::io::Write>(
    tar: &mut tar::Builder<W>,
    abs: &Path,
    arc_name: &str,
) -> MainResult<Option<BackupEntry>> {
    let info = match entry_info_io(arc_name, abs) {
        Ok(info) => info,
        Err(err) if is_not_found(&err) => return Ok(None),
        Err(err) => return Err(io_failure(abs, &err)),
    };
    match append_entry_io(tar, abs, Path::new(arc_name)) {
        Ok(()) => Ok(Some(info)),
        Err(err) if is_not_found(&err) => Ok(None),
        Err(err) => Err(io_failure(Path::new(arc_name), &err)),
    }
}

/// 保留最新 `keep` 份**文件名以 `prefix` 开头**的 `*.tar.gz`，其余删除；返回被删的路径。
///
/// 备份与契约归档共用：备份传 `<项目名>-`，契约传 `<项目名>-contract-`（前缀不同 → 互不误删）。
pub(crate) fn prune_prefixed(
    archive: &Path,
    prefix: &str,
    keep: usize,
) -> MainResult<Vec<PathBuf>> {
    if keep == 0 {
        return Ok(Vec::new());
    }
    let Some(dir) = archive.parent() else {
        return Ok(Vec::new());
    };
    let mut olds: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(dir).source_resource().with(dir)? {
        let entry = entry.source_resource()?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(prefix) && name.ends_with(".tar.gz") {
            olds.push(entry.path());
        }
    }
    // 文件名内嵌时间戳（`%Y%m%d-%H%M%S`），字典序 = 时间序；保留末尾 keep 个
    olds.sort();
    let mut pruned = Vec::new();
    if olds.len() > keep {
        for old in &olds[..olds.len() - keep] {
            std::fs::remove_file(old).source_resource().with(old)?;
            pruned.push(old.clone());
        }
    }
    Ok(pruned)
}

/// 把 `src` 内容合并进 `dst`（递归；覆盖同名文件；符号链接按链接复制）。
fn merge_copy(src: &Path, dst: &Path) -> MainResult<()> {
    let meta = std::fs::symlink_metadata(src).source_resource().with(src)?;
    if meta.file_type().is_symlink() {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .source_resource()
                .with(parent)?;
        }
        if std::fs::symlink_metadata(dst).is_ok() {
            std::fs::remove_file(dst).source_resource().with(dst)?;
        }
        let link = std::fs::read_link(src).source_resource().with(src)?;
        std::os::unix::fs::symlink(&link, dst)
            .source_resource()
            .with(dst)?;
    } else if meta.is_dir() {
        std::fs::create_dir_all(dst).source_resource().with(dst)?;
        for entry in std::fs::read_dir(src).source_resource().with(src)? {
            let entry = entry.source_resource()?;
            merge_copy(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        place_file(src, dst)?;
    }
    Ok(())
}

/// 把一个普通文件落到 `dst`：**同目录暂存 + `rename`**。
///
/// 为什么不是 `fs::copy(src, dst)` 原地覆盖：目标可能**不归当前用户**。现场真实一例 ——
/// `configs/gateway/state/wist-gateway-store.db*` 是**容器身份**（`999:999`）建的
/// （`align-host-perms.sh` 刻意不碰容器自建的库），而 `prj restore` 以**部署账号**跑：
/// 原地打开写入会被 `EACCES` 挡住，症状是「备份**收得进**、还原**写不回**」。
/// `rename(2)` 只要求**目录**可写、**不要求目标文件可写**，所以能把目标直接换掉 ——
/// 这也是不需要提权的唯一办法。附带好处：单个文件的落盘是原子的，不会留半截。
fn place_file(src: &Path, dst: &Path) -> MainResult<()> {
    if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .source_resource()
            .with(parent)?;
    }
    // 目标已存在且是**目录**时，`rename` 只会给出 ENOTDIR/EISDIR 这种看不懂的话，先说人话。
    if std::fs::symlink_metadata(dst)
        .map(|meta| meta.is_dir())
        .unwrap_or(false)
    {
        return Err(MainReason::logic_detail(format!(
            "还原时目标是一个目录，不能用文件覆盖：{}",
            dst.display()
        )));
    }
    let dir = dst.parent().unwrap_or_else(|| Path::new("."));
    let name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "restored".into());
    // 暂存文件与目标**同目录**：`rename` 才落在同一个文件系统上，且只需目录写权限。
    let staged = dir.join(format!(".{name}.restore-{}", std::process::id()));
    let _ = std::fs::remove_file(&staged);
    if let Err(err) = std::fs::copy(src, &staged) {
        let _ = std::fs::remove_file(&staged);
        return Err(MainReason::logic_detail(format!(
            "写入暂存文件 {} 失败：{err}",
            staged.display()
        )));
    }
    if let Err(err) = std::fs::rename(&staged, dst) {
        let _ = std::fs::remove_file(&staged);
        return Err(MainReason::logic_detail(format!(
            "换上 {} 失败：{err}\n  \
             目标可能归别的属主（现场典型：容器身份 999:999 建的文件），且它所在目录 {} 对当前用户不可写 —— \
             停掉容器后重试，或先 `sudo rm -f` 该文件。",
            dst.display(),
            dir.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// 造一个"现场"：configs/state/*.pem（含私钥）、store.db、一个不声明的 junk.log。
    fn make_site(root: &Path, sys: &str) {
        let s = root.join(sys);
        std::fs::create_dir_all(s.join("configs/state")).unwrap();
        std::fs::write(
            s.join("configs/state/gateway-ca.key.pem"),
            "-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----\n",
        )
        .unwrap();
        std::fs::write(s.join("configs/state/store.db"), b"db").unwrap();
        std::fs::write(s.join("configs/some.log"), b"huge log").unwrap();
        std::fs::create_dir_all(s.join("sys")).unwrap();
        std::fs::write(s.join("sys/sys_model.yml"), "name: web").unwrap();
    }

    fn sel(name: &str, include: &[&str]) -> ResolvedSystem {
        let include = include.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        ResolvedSystem {
            name: name.to_string(),
            include: compile_path_patterns(&include, "backup").unwrap(),
            exclude: Vec::new(),
        }
    }

    /// 造一个最小运维项目（`ops-prj.yml` + `_gal/work.gxl`），供 `OpsProject::load`。
    fn init_project(root: &Path, ops_yaml: &str) {
        std::fs::create_dir_all(root.join("_gal")).unwrap();
        std::fs::write(root.join("_gal/work.gxl"), "mod envs {}\nmod main {}\n").unwrap();
        std::fs::write(root.join("ops-prj.yml"), ops_yaml).unwrap();
    }

    #[test]
    fn test_backup_collects_only_declared_and_flags_secrets() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        make_site(root, "web-stack");
        let out = root.join(".backup");

        let report = backup_systems(
            "cust",
            root,
            &[sel(
                "web-stack",
                &["configs/state/*.pem", "configs/state/store.db"],
            )],
            &out,
            10,
        )
        .unwrap();

        let paths: Vec<&str> = report.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"web-stack/configs/state/gateway-ca.key.pem"));
        assert!(paths.contains(&"web-stack/configs/state/store.db"));
        // 未声明的不收
        assert!(!paths.iter().any(|p| p.ends_with("some.log")));
        // 私钥被点名
        assert_eq!(report.secret_entries().count(), 1);
        assert!(
            report
                .secret_entries()
                .next()
                .unwrap()
                .path
                .ends_with("gateway-ca.key.pem")
        );
        // sha256 是 64 位十六进制
        assert_eq!(report.entries[0].sha256.len(), 64);
    }

    #[test]
    fn test_backup_respects_exclude() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        make_site(root, "web-stack");
        let out = root.join(".backup");

        let mut s = sel("web-stack", &["configs"]);
        s.exclude = compile_path_patterns(&["configs/state/*.pem".to_string()], "backup").unwrap();
        let report = backup_systems("cust", root, &[s], &out, 10).unwrap();
        let paths: Vec<&str> = report.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"web-stack/configs/state/store.db"));
        assert!(!paths.iter().any(|p| p.ends_with(".pem")));
    }

    #[test]
    fn test_backup_prune_keeps_newest() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        make_site(root, "web-stack");
        let out = root.join(".backup");
        std::fs::create_dir_all(&out).unwrap();
        for ts in ["20260101-000000", "20260102-000000", "20260103-000000"] {
            std::fs::write(out.join(format!("cust-{ts}.tar.gz")), b"x").unwrap();
        }

        let report =
            backup_systems("cust", root, &[sel("web-stack", &["configs"])], &out, 2).unwrap();
        // 新打的 1 份 + 原有里保留最新 1 份 = 2 份；被删 2 份
        assert_eq!(report.pruned.len(), 2);
        let left: Vec<String> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(left.len(), 2, "left={left:?}");
    }

    #[test]
    fn test_backup_restore_round_trip() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("site");
        let out = tmp.path().join("backup");
        std::fs::create_dir_all(&root).unwrap();
        make_site(&root, "web-stack");

        let report = backup_systems(
            "cust",
            &root,
            &[sel(
                "web-stack",
                &["configs/state/*.pem", "configs/state/store.db"],
            )],
            &out,
            10,
        )
        .unwrap();

        // 模拟现场丢失：删掉 configs/state
        std::fs::remove_dir_all(root.join("web-stack/configs/state")).unwrap();
        assert!(!root.join("web-stack/configs/state/store.db").exists());

        let r = restore(&root, &report.archive, false).unwrap();
        assert_eq!(r.entries, vec!["web-stack".to_string()]);
        assert_eq!(
            std::fs::read(root.join("web-stack/configs/state/store.db")).unwrap(),
            b"db"
        );
        assert!(
            std::fs::read_to_string(root.join("web-stack/configs/state/gateway-ca.key.pem"))
                .unwrap()
                .contains("BEGIN PRIVATE KEY")
        );
        // 临时目录不留
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(".restore-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
    }

    #[test]
    fn test_restore_replaces_a_target_the_user_cannot_write() {
        // 现场真实一例：`configs/gateway/state/wist-gateway-store.db*` 归**容器身份**
        // （999:999）所有，而 `prj restore` 以部署账号跑 —— 原地覆盖会 EACCES，
        // 于是「备份收得进、还原写不回」。工具得靠「同目录暂存 + rename」换掉它。
        // 这里用 0444 模拟「目标不可写」（rename 只要求目录可写）。
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("site");
        let out = tmp.path().join("backup");
        std::fs::create_dir_all(&root).unwrap();
        make_site(&root, "web-stack");

        let report = backup_systems(
            "cust",
            &root,
            &[sel("web-stack", &["configs/state/store.db"])],
            &out,
            10,
        )
        .unwrap();

        let live = root.join("web-stack/configs/state/store.db");
        let from_backup = std::fs::read(&live).unwrap();
        // 先把现场改成不同内容，再置为「不可写」——模拟「归别人所有、写不动」
        std::fs::write(&live, b"stale").unwrap();
        let mut perm = std::fs::metadata(&live).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&live, perm).unwrap();
        assert!(
            std::fs::write(&live, b"nope").is_err(),
            "前提：目标此时确实不可写"
        );

        restore(&root, &report.archive, false).unwrap();
        assert_eq!(
            std::fs::read(&live).unwrap(),
            from_backup,
            "不可写的目标也必须被换掉（否则就是「备份收得进、还原写不回」那个缺陷）"
        );
        // 不得留下暂存文件
        let leftovers: Vec<_> = std::fs::read_dir(live.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".restore-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
    }

    #[test]
    fn test_restore_dry_run_changes_nothing() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("site");
        let out = tmp.path().join("backup");
        std::fs::create_dir_all(&root).unwrap();
        make_site(&root, "web-stack");

        let report = backup_systems(
            "cust",
            &root,
            &[sel("web-stack", &["configs/state/store.db"])],
            &out,
            10,
        )
        .unwrap();
        std::fs::remove_dir_all(root.join("web-stack/configs")).unwrap();

        let r = restore(&root, &report.archive, true).unwrap();
        assert!(r.dry_run);
        assert_eq!(r.entries, vec!["web-stack".to_string()]);
        // dry-run 不落地
        assert!(!root.join("web-stack/configs/state/store.db").exists());
    }

    #[test]
    fn test_list_archive() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        make_site(root, "web-stack");
        let out = root.join(".backup");
        let report = backup_systems(
            "cust",
            root,
            &[sel("web-stack", &["configs/state/store.db"])],
            &out,
            10,
        )
        .unwrap();
        let listed = list_archive(&report.archive).unwrap();
        assert_eq!(listed, vec!["web-stack/configs/state/store.db".to_string()]);
    }

    #[test]
    fn test_system_backup_round_trip_flags_secrets_and_uses_relative_entries() {
        let tmp = TempDir::new().unwrap();
        let sys_root = tmp.path().join("demo-stack");
        std::fs::create_dir_all(sys_root.join("identity/cred/signing/roots")).unwrap();
        std::fs::create_dir_all(sys_root.join("configs/cred")).unwrap();
        std::fs::write(
            sys_root.join("sys-prj.yml"),
            "test_envs:\n  dep_root: ''\n  deps: []\nbackup:\n  - configs\n  - identity/cred/signing\n",
        )
        .unwrap();
        std::fs::write(sys_root.join("configs/cred/cred.toml"), "x=1\n").unwrap();
        std::fs::write(
            sys_root.join("identity/cred/signing/roots/root-2.key"),
            "-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----\n",
        )
        .unwrap();
        std::fs::write(
            sys_root.join("identity/cred/signing/issuer-roots.json"),
            r#"{"roots":[]}"#,
        )
        .unwrap();

        let report = backup_system_root(&sys_root, None, 10).unwrap();
        assert_eq!(report.archive.parent(), Some(tmp.path()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&report.archive)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600,
                "含私钥的备份归档必须是 0600"
            );
        }
        let paths: Vec<&str> = report.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"configs/cred/cred.toml"));
        assert!(paths.contains(&"identity/cred/signing/roots/root-2.key"));
        assert_eq!(report.secret_entries().count(), 1);
        assert!(
            report
                .secret_entries()
                .next()
                .unwrap()
                .path
                .ends_with("root-2.key")
        );
        let listed = list_archive(&report.archive).unwrap();
        assert!(listed.contains(&"identity/cred/signing/issuer-roots.json".to_string()));
        assert!(
            !listed.iter().any(|p| p.contains("manifest")),
            "内部清单不应出现在 list 输出：{listed:?}"
        );

        // 模拟身份/签名目录丢失，再从系统级归档恢复。
        std::fs::remove_dir_all(sys_root.join("identity")).unwrap();
        let restored = restore(&sys_root, &report.archive, false).unwrap();
        assert_eq!(restored.entries, vec!["configs", "identity"]);
        assert!(
            std::fs::read_to_string(sys_root.join("identity/cred/signing/roots/root-2.key"))
                .unwrap()
                .contains("PRIVATE KEY")
        );
        assert!(
            !sys_root.join(".gops-backup-manifest.json").exists(),
            "内部清单不得还原到系统目录"
        );
    }

    #[test]
    fn test_system_backup_refuses_archive_inside_system_root() {
        let tmp = TempDir::new().unwrap();
        let sys_root = tmp.path().join("demo-stack");
        std::fs::create_dir_all(sys_root.join("configs")).unwrap();
        std::fs::write(
            sys_root.join("sys-prj.yml"),
            "test_envs:\n  dep_root: ''\n  deps: []\nbackup:\n  - configs\n",
        )
        .unwrap();
        std::fs::write(sys_root.join("configs/a.txt"), "a").unwrap();

        // 绝对路径落在系统根内 → 拒绝（否则归档会把自己收进去）。
        let inside = sys_root.join("backup.tar.gz");
        let err = backup_system_root(&sys_root, Some(&inside), 10).unwrap_err();
        assert!(format!("{err}").contains("不能落在系统目录内"), "{err}");
        assert!(!inside.exists());

        // 相对路径同样按系统根解析，默认会落进系统根 → 拒绝。
        let err = backup_system_root(&sys_root, Some(Path::new("backup.tar.gz")), 10).unwrap_err();
        assert!(format!("{err}").contains("不能落在系统目录内"), "{err}");
        assert!(!sys_root.join("backup.tar.gz").exists());

        // `../` 落到上一级目录 → 允许。
        let report =
            backup_system_root(&sys_root, Some(Path::new("../outside.tar.gz")), 10).unwrap();
        assert_eq!(report.archive, tmp.path().join("outside.tar.gz"));
    }

    #[test]
    fn test_system_backup_restore_rejects_tampered_or_extra_entries() {
        let tmp = TempDir::new().unwrap();
        let sys_root = tmp.path().join("demo-stack");
        std::fs::create_dir_all(sys_root.join("configs")).unwrap();
        std::fs::write(
            sys_root.join("sys-prj.yml"),
            "test_envs:\n  dep_root: ''\n  deps: []\nbackup:\n  - configs\n",
        )
        .unwrap();
        std::fs::write(sys_root.join("configs/a.txt"), "original").unwrap();
        let report = backup_system_root(&sys_root, None, 10).unwrap();

        let scratch = tmp.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let file = File::open(&report.archive).unwrap();
        let mut ar = tar::Archive::new(GzDecoder::new(file));
        ar.unpack(&scratch).unwrap();

        // 篡改一个已入清单的文件并重打归档。
        std::fs::write(scratch.join("configs/a.txt"), "tampered").unwrap();
        let tampered = tmp.path().join("tampered.tar.gz");
        repack_dir(&scratch, &tampered);
        std::fs::remove_dir_all(sys_root.join("configs")).unwrap();
        let err = restore(&sys_root, &tampered, false).unwrap_err();
        assert!(format!("{err}").contains("校验失败"), "{err}");
        assert!(
            !sys_root.join("configs/a.txt").exists(),
            "校验失败不得部分还原"
        );

        // 清单外条目注入。
        let scratch2 = tmp.path().join("scratch2");
        std::fs::create_dir_all(&scratch2).unwrap();
        let file = File::open(&report.archive).unwrap();
        let mut ar = tar::Archive::new(GzDecoder::new(file));
        ar.unpack(&scratch2).unwrap();
        std::fs::write(scratch2.join("extra.txt"), "injected").unwrap();
        let injected = tmp.path().join("injected.tar.gz");
        repack_dir(&scratch2, &injected);
        let err = restore(&sys_root, &injected, false).unwrap_err();
        assert!(format!("{err}").contains("清单外条目"), "{err}");
        assert!(!sys_root.join("extra.txt").exists());
    }

    #[test]
    fn test_system_backup_keeps_newest_archives() {
        let tmp = TempDir::new().unwrap();
        let sys_root = tmp.path().join("demo-stack");
        std::fs::create_dir_all(sys_root.join("configs")).unwrap();
        std::fs::write(
            sys_root.join("sys-prj.yml"),
            "test_envs:\n  dep_root: ''\n  deps: []\nbackup:\n  - configs\n",
        )
        .unwrap();
        std::fs::write(sys_root.join("configs/a.txt"), "a").unwrap();
        let old1 = tmp.path().join("demo-stack-backup-20200101-000000.tar.gz");
        let old2 = tmp.path().join("demo-stack-backup-20200102-000000.tar.gz");
        std::fs::write(&old1, b"old1").unwrap();
        std::fs::write(&old2, b"old2").unwrap();

        let report = backup_system_root(&sys_root, None, 2).unwrap();
        assert_eq!(report.pruned, vec![old1]);
        assert!(old2.exists());
        assert!(report.archive.exists());
    }

    /// 备份写入阶段：文件被并发删除（`ENOENT`）时跳过该条目，其余条目照常入档。
    #[test]
    fn test_backup_write_skips_vanished_entries() {
        let tmp = TempDir::new().unwrap();
        let keep = tmp.path().join("keep.txt");
        std::fs::write(&keep, b"keep").unwrap();
        let gone = tmp.path().join("gone.jsonl");
        let archive = tmp.path().join("out.tar.gz");

        let file = create_archive_file(&archive).unwrap();
        let encoder = GzEncoder::new(file, Compression::default());
        let mut tar = tar::Builder::new(encoder);
        assert!(
            append_backup_entry(&mut tar, &keep, "sys/keep.txt")
                .unwrap()
                .is_some()
        );
        assert!(
            append_backup_entry(&mut tar, &gone, "sys/gone.jsonl")
                .unwrap()
                .is_none(),
            "并发消失的文件应被跳过，而不是让整次备份失败"
        );
        assert!(
            !append_entry_tolerant(&mut tar, &gone, Path::new("sys/gone.jsonl")).unwrap(),
            "契约导出共用的宽容写入也应跳过消失文件"
        );
        finish_archive(tar).unwrap();

        assert_eq!(list_archive(&archive).unwrap(), vec!["sys/keep.txt"]);
        // 严格校验路径不宽容：缺文件仍然报错。
        assert!(entry_info("sys/gone.jsonl", &gone).is_err());
    }

    /// 系统级备份：清单按实际写入条目生成，消失文件不影响还原校验。
    #[test]
    fn test_system_backup_skips_vanished_file_and_restore_still_verifies() {
        let tmp = TempDir::new().unwrap();
        let sys_root = tmp.path().join("demo-stack");
        std::fs::create_dir_all(sys_root.join("configs/state")).unwrap();
        std::fs::write(sys_root.join("configs/state/a.txt"), "a").unwrap();
        std::fs::write(sys_root.join("configs/state/b.txt"), "b").unwrap();
        let rels = vec![
            PathBuf::from("configs/state/a.txt"),
            PathBuf::from("configs/state/transient.jsonl"),
            PathBuf::from("configs/state/b.txt"),
        ];
        let archive = tmp.path().join("demo-backup.tar.gz");
        let tmp_archive = temp_archive_path(&archive).unwrap();

        let (entries, skipped) = write_system_archive(&tmp_archive, &sys_root, &rels).unwrap();
        assert_eq!(skipped, 1, "消失的瞬态文件被跳过");
        assert_eq!(entries.len(), 2);
        assert!(!entries.iter().any(|e| e.path.contains("transient")));
        rename_temp_archive(&tmp_archive, &archive).unwrap();

        std::fs::remove_dir_all(sys_root.join("configs")).unwrap();
        restore(&sys_root, &archive, false).unwrap();
        assert_eq!(
            std::fs::read_to_string(sys_root.join("configs/state/a.txt")).unwrap(),
            "a"
        );
        assert_eq!(
            std::fs::read_to_string(sys_root.join("configs/state/b.txt")).unwrap(),
            "b"
        );
        assert!(!sys_root.join("configs/state/transient.jsonl").exists());
    }

    /// 项目级备份成功时不留临时归档；rename 失败时清理临时文件、目标不落残件。
    #[test]
    fn test_archive_is_written_atomically_and_cleans_tmp_on_failure() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("site");
        let out = tmp.path().join("backup");
        std::fs::create_dir_all(&root).unwrap();
        make_site(&root, "web-stack");

        let report =
            backup_systems("cust", &root, &[sel("web-stack", &["configs"])], &out, 10).unwrap();
        assert!(report.archive.exists());
        let leftovers: Vec<String> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");

        // rename 失败（目标被同名目录占着）：临时文件要清掉，目标路径不能出一个半截归档。
        let blocked = tmp.path().join("blocked.tar.gz");
        std::fs::create_dir_all(&blocked).unwrap();
        let staged = temp_archive_path(&blocked).unwrap();
        std::fs::write(&staged, b"partial").unwrap();
        let err = rename_temp_archive(&staged, &blocked).unwrap_err();
        assert!(format!("{err}").contains("rename"), "{err}");
        assert!(!staged.exists(), "失败必须清理临时文件");
        assert!(blocked.is_dir(), "目标不能被当作半截归档覆盖");
    }

    fn repack_dir(dir: &Path, archive: &Path) {
        let file = File::create(archive).unwrap();
        let encoder = GzEncoder::new(file, Compression::default());
        let mut tar = tar::Builder::new(encoder);
        let mut entries: Vec<_> = walkdir::WalkDir::new(dir)
            .into_iter()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().is_file())
            .collect();
        entries.sort_by_key(|entry| entry.path().to_path_buf());
        for entry in entries {
            let rel = entry.path().strip_prefix(dir).unwrap();
            tar.append_path_with_name(entry.path(), rel).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn test_system_backup_requires_backup_declaration() {
        let tmp = TempDir::new().unwrap();
        let sys_root = tmp.path().join("empty-stack");
        std::fs::create_dir_all(&sys_root).unwrap();
        std::fs::write(
            sys_root.join("sys-prj.yml"),
            "test_envs:\n  dep_root: ''\n  deps: []\n",
        )
        .unwrap();
        let err = backup_system_root(&sys_root, None, 10).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("backup"), "{msg}");
    }

    #[test]
    fn test_system_backup_errors_when_backup_patterns_match_nothing() {
        let tmp = TempDir::new().unwrap();
        let sys_root = tmp.path().join("empty-pattern-stack");
        std::fs::create_dir_all(&sys_root).unwrap();
        std::fs::write(
            sys_root.join("sys-prj.yml"),
            "test_envs:\n  dep_root: ''\n  deps: []\nbackup:\n  - missing-dir\n",
        )
        .unwrap();
        let err = backup_system_root(&sys_root, None, 10).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("没有命中任何文件"), "{msg}");
    }

    #[test]
    fn test_entry_info_symlink_hashes_link_target() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("real.txt");
        std::fs::write(&target, "payload").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink("real.txt", &link).unwrap();

        let info = entry_info("sys/link", &link).unwrap();
        assert_eq!(info.size, 0);
        assert!(!info.secret);
        // 与直接对链接目标字符串取摘要一致
        assert_eq!(info.sha256, hex(&Sha256::digest(b"real.txt")));
    }

    #[test]
    fn test_prune_only_touches_same_project() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        make_site(root, "web-stack");
        let out = root.join(".backup");
        std::fs::create_dir_all(&out).unwrap();
        for ts in ["20260101-000000", "20260102-000000", "20260103-000000"] {
            std::fs::write(out.join(format!("cust-{ts}.tar.gz")), b"x").unwrap();
        }
        // 另一个项目的归档：**不在**清理范围
        std::fs::write(out.join("other-20260101-000000.tar.gz"), b"x").unwrap();

        let report =
            backup_systems("cust", root, &[sel("web-stack", &["configs"])], &out, 1).unwrap();
        assert_eq!(
            report.pruned.len(),
            3,
            "旧 cust-* 应被清掉：{:?}",
            report.pruned
        );
        assert!(
            out.join("other-20260101-000000.tar.gz").exists(),
            "别家项目的归档不能被顺手删"
        );
        let cust_left: Vec<String> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("cust-"))
            .collect();
        assert_eq!(
            cust_left.len(),
            1,
            "keep=1：只在 cust 里留最新一份 {cust_left:?}"
        );
    }

    /// 项目侧 `include`（现场增量）要能收到系统声明之外的路径。
    #[test]
    fn test_ops_project_backup_honors_project_include() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("prj");
        let dest = tmp.path().join("bk");
        init_project(
            &root,
            &format!(
                "name: cust\nwork_envs:\n  dep_root: ''\n  deps: []\nsys_models:\n- sys:\n    name: web-stack\n    kind: docker-compose\n    vender: ''\n  addr:\n    url: http://example.com/web-stack.tar.gz\nbackup:\n  target: {}\n  systems:\n    - name: web-stack\n      include:\n        - extra/*.txt\n",
                dest.display()
            ),
        );
        let s = root.join("web-stack");
        std::fs::create_dir_all(s.join("configs/state")).unwrap();
        std::fs::write(s.join("configs/state/a.pem"), "pem").unwrap();
        std::fs::create_dir_all(s.join("extra")).unwrap();
        std::fs::write(s.join("extra/note.txt"), "note").unwrap();
        std::fs::write(
            s.join("sys-prj.yml"),
            "test_envs:\n  dep_root: ''\n  deps: []\nbackup:\n  - configs/state/*.pem\n",
        )
        .unwrap();

        let prj = OpsProject::load(&root).unwrap();
        let report = prj.backup().unwrap();
        let paths: Vec<&str> = report.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(
            paths.contains(&"web-stack/configs/state/a.pem"),
            "{paths:?}"
        );
        assert!(
            paths.contains(&"web-stack/extra/note.txt"),
            "项目侧 include 的现场增量应被收：{paths:?}"
        );
    }

    /// `contract:` 的内容**不进** `prj backup`（走独立归档）：只收 `backup:` 声明的现场态。
    #[test]
    fn test_ops_project_backup_excludes_contract() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("prj");
        let dest = tmp.path().join("bk");
        init_project(
            &root,
            &format!(
                "name: cust\nwork_envs:\n  dep_root: ''\n  deps: []\nsys_models:\n- sys:\n    name: web-stack\n    kind: docker-compose\n    vender: ''\n  addr:\n    url: http://example.com/web-stack.tar.gz\nbackup:\n  target: {}\n",
                dest.display()
            ),
        );
        let s = root.join("web-stack");
        std::fs::create_dir_all(s.join("configs/gateway")).unwrap();
        std::fs::write(s.join("configs/gateway/public.yml"), "domain: x\n").unwrap();
        std::fs::write(s.join(".env"), "APP=demo\n").unwrap();
        std::fs::write(
            s.join("sys-prj.yml"),
            "test_envs:\n  dep_root: ''\n  deps: []\ncontract:\n  - configs\nbackup:\n  - .env\n",
        )
        .unwrap();

        let prj = OpsProject::load(&root).unwrap();
        let report = prj.backup().unwrap();
        let paths: Vec<&str> = report.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(
            paths.contains(&"web-stack/.env"),
            "backup 应含 .env：{paths:?}"
        );
        assert!(
            !paths.iter().any(|p| p.contains("configs")),
            "contract（configs）不应被收进 backup：{paths:?}"
        );
    }

    /// 项目侧 `systems` 点名了一个未导入/不存在的系统：跳过、不报错。
    #[test]
    fn test_ops_project_backup_skips_unimported_named_system() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("prj");
        let dest = tmp.path().join("bk");
        init_project(
            &root,
            &format!(
                "name: cust\nwork_envs:\n  dep_root: ''\n  deps: []\nsys_models:\n- sys:\n    name: web-stack\n    kind: docker-compose\n    vender: ''\n  addr:\n    url: http://example.com/web-stack.tar.gz\nbackup:\n  target: {}\n  systems:\n    - name: nope\n",
                dest.display()
            ),
        );

        let prj = OpsProject::load(&root).unwrap();
        let report = prj.backup().expect("未导入的系统应跳过而不是报错");
        assert!(report.entries.is_empty(), "{:?}", report.entries);
    }

    #[test]
    fn test_looks_like_secret() {
        assert!(looks_like_secret(b"-----BEGIN PRIVATE KEY-----"));
        assert!(!looks_like_secret(b"just a log line"));
        assert!(!looks_like_secret(b"public info"));
    }

    #[test]
    fn test_collect_matching_skips_top_level_values() {
        let tmp = TempDir::new().unwrap();
        let s = tmp.path().join("web-stack");
        std::fs::create_dir_all(s.join("configs")).unwrap();
        std::fs::write(s.join("configs/a.pem"), "x").unwrap();
        std::os::unix::fs::symlink("../values", s.join("values")).unwrap();

        let inc = compile_path_patterns(&["configs".to_string()], "backup").unwrap();
        let out = collect_matching(&s, &inc, &[]).unwrap();
        assert_eq!(out, vec![PathBuf::from("configs/a.pem")]);
    }

    #[test]
    fn test_prune_no_op_when_keep_zero_or_larger_than_count() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        make_site(root, "web-stack");
        let out = root.join(".backup");
        std::fs::create_dir_all(&out).unwrap();
        for ts in ["20260101-000000", "20260102-000000"] {
            std::fs::write(out.join(format!("cust-{ts}.tar.gz")), b"x").unwrap();
        }

        // keep=0：视为“不清理”（文档化行为），一份不删
        let r0 = backup_systems("cust", root, &[sel("web-stack", &["configs"])], &out, 0).unwrap();
        assert!(r0.pruned.is_empty());
        assert!(out.join("cust-20260101-000000.tar.gz").exists());

        // keep 大于总份数：也不删
        let r9 = backup_systems("cust", root, &[sel("web-stack", &["configs"])], &out, 9).unwrap();
        assert!(r9.pruned.is_empty());
        assert!(out.join("cust-20260101-000000.tar.gz").exists());
    }

    #[test]
    fn test_prune_prefixed_respects_prefix_and_keeps_newest() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        // 契约归档（前缀 `proj-contract-`）3 份 + 备份归档（前缀 `proj-`）+ 别家项目
        for ts in ["20200101-000000", "20200102-000000", "20200103-000000"] {
            std::fs::write(dir.join(format!("proj-contract-{ts}.tar.gz")), b"x").unwrap();
        }
        std::fs::write(dir.join("proj-20200101-000000.tar.gz"), b"x").unwrap();
        std::fs::write(dir.join("other-contract-20200101-000000.tar.gz"), b"x").unwrap();

        let newest = dir.join("proj-contract-20200103-000000.tar.gz");
        let pruned = prune_prefixed(&newest, "proj-contract-", 1).unwrap();
        assert_eq!(pruned.len(), 2, "应删掉 2 份旧的契约归档：{pruned:?}");
        assert!(newest.exists(), "最新一份必须保留");
        // 前缀不同 → 互不误删
        assert!(dir.join("proj-20200101-000000.tar.gz").exists());
        assert!(dir.join("other-contract-20200101-000000.tar.gz").exists());
    }

    #[test]
    fn test_symlink_survives_backup_restore() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("site");
        let out = tmp.path().join("backup");
        let s = root.join("web-stack");
        std::fs::create_dir_all(s.join("configs")).unwrap();
        std::fs::create_dir_all(s.join("releases/v1")).unwrap();
        std::fs::write(s.join("releases/v1/app.conf"), "v1").unwrap();
        std::os::unix::fs::symlink("releases/v1", s.join("configs/current")).unwrap();

        let report =
            backup_systems("cust", &root, &[sel("web-stack", &["configs"])], &out, 10).unwrap();
        std::fs::remove_dir_all(&s).unwrap();
        restore(&root, &report.archive, false).unwrap();

        let link = s.join("configs/current");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "符号链接应按链接还原，不能解引用"
        );
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            PathBuf::from("releases/v1")
        );
    }

    #[test]
    fn test_restore_recreates_deleted_system_dir() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("site");
        let out = tmp.path().join("backup");
        std::fs::create_dir_all(&root).unwrap();
        make_site(&root, "web-stack");

        let report = backup_systems(
            "cust",
            &root,
            &[sel("web-stack", &["configs/state/store.db"])],
            &out,
            10,
        )
        .unwrap();
        // 整目录被删（不只是文件）
        std::fs::remove_dir_all(root.join("web-stack")).unwrap();

        let r = restore(&root, &report.archive, false).unwrap();
        assert_eq!(r.entries, vec!["web-stack".to_string()]);
        assert_eq!(
            std::fs::read(root.join("web-stack/configs/state/store.db")).unwrap(),
            b"db"
        );
    }

    #[test]
    fn test_restore_errors_on_missing_archive() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("site");
        std::fs::create_dir_all(&root).unwrap();
        let missing = tmp.path().join("nope.tar.gz");

        let err = restore(&root, &missing, false).unwrap_err();
        assert!(
            err.detail().is_some() || err.reason().error_code() > 0,
            "应报错而非 panic"
        );
        // 失败路径也不应在现场留下临时目录
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(".restore-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
    }

    #[test]
    fn test_restore_errors_on_corrupt_archive_and_cleans_tmp() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("site");
        std::fs::create_dir_all(&root).unwrap();
        let bad = tmp.path().join("bad.tar.gz");
        std::fs::write(&bad, b"this is not a gzip stream").unwrap();

        assert!(restore(&root, &bad, false).is_err());
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(".restore-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
    }

    /// 项目侧未声明 `backup` 时的默认：落点 `<root>/.backup`、全系统。
    #[test]
    fn test_ops_project_backup_default_plan_reads_sys_decl() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("prj");
        std::fs::create_dir_all(root.join("_gal")).unwrap();
        std::fs::write(root.join("_gal/work.gxl"), "mod envs {}\nmod main {}\n").unwrap();
        std::fs::write(
            root.join("ops-prj.yml"),
            "name: cust\nwork_envs:\n  dep_root: ''\n  deps: []\nsys_models:\n- sys:\n    name: web-stack\n    kind: docker-compose\n    vender: ''\n  addr:\n    url: http://example.com/web-stack.tar.gz\n",
        )
        .unwrap();
        let s = root.join("web-stack");
        std::fs::create_dir_all(s.join("configs/state")).unwrap();
        std::fs::write(s.join("configs/state/x.pem"), "pem").unwrap();
        std::fs::write(s.join("configs/other.log"), "log").unwrap();
        std::fs::write(
            s.join("sys-prj.yml"),
            "test_envs:\n  dep_root: ''\n  deps: []\nbackup:\n  - configs/state/*.pem\n",
        )
        .unwrap();

        let prj = OpsProject::load(&root).unwrap();
        let report = prj.backup().unwrap();

        assert!(
            report.archive.starts_with(root.join(".backup")),
            "默认落点应在 <项目根>/.backup：{:?}",
            report.archive
        );
        let paths: Vec<&str> = report.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["web-stack/configs/state/x.pem"]);
    }

    /// 系统声明的 `backup` 是扁平列表；项目侧 target 生效。
    #[test]
    fn test_ops_project_backup_honors_decl_and_target() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("prj");
        let dest = tmp.path().join("bk");
        std::fs::create_dir_all(root.join("_gal")).unwrap();
        std::fs::write(root.join("_gal/work.gxl"), "mod envs {}\nmod main {}\n").unwrap();
        std::fs::write(
            root.join("ops-prj.yml"),
            format!(
                "name: cust\nwork_envs:\n  dep_root: ''\n  deps: []\nsys_models:\n- sys:\n    name: web-stack\n    kind: docker-compose\n    vender: ''\n  addr:\n    url: http://example.com/web-stack.tar.gz\nbackup:\n  target: {}\n  keep: 3\n  systems:\n    - name: web-stack\n",
                dest.display()
            ),
        )
        .unwrap();
        let s = root.join("web-stack");
        std::fs::create_dir_all(s.join("configs")).unwrap();
        std::fs::write(s.join("configs/a.pem"), "pem").unwrap();
        std::fs::create_dir_all(s.join("packages")).unwrap();
        std::fs::write(s.join("packages/pkg.tar.gz"), "pkg").unwrap();
        std::fs::write(
            s.join("sys-prj.yml"),
            "test_envs:\n  dep_root: ''\n  deps: []\nbackup:\n  - configs/*.pem\n  - packages\n",
        )
        .unwrap();

        let prj = OpsProject::load(&root).unwrap();
        let report = prj.backup().unwrap();

        assert!(
            report.archive.starts_with(&dest),
            "应落到项目声明的 target：{:?}",
            report.archive
        );
        let paths: Vec<&str> = report.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(
            paths.contains(&"web-stack/configs/a.pem"),
            "configs 应在选取里：{paths:?}"
        );
        assert!(
            paths.contains(&"web-stack/packages/pkg.tar.gz"),
            "packages 应在选取里：{paths:?}"
        );
    }
}
