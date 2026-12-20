use std::path::{Path, PathBuf};

use clap::{Args, Parser};
use derive_getters::Getters;
use dialoguer::Select;
use galaxy_ops::const_vars::{SPEC_DIR, USER_VALUE_FILE, VALUE_DIR};
use galaxy_ops::error::MainResult;
use galaxy_ops::infra::DfxArgsGetter;
use galaxy_ops::module::ModelSTD;
use galaxy_ops::module::model::MMOperator;
use galaxy_ops::ops_prj::backup::{backup_system_root, list_archive, restore};
use galaxy_ops::prelude::{ErrorConv, ErrorOwe};
use galaxy_ops::project::load_value_file;
use galaxy_ops::report;
use galaxy_ops::system::lock::DeliverLock;
use galaxy_ops::system::operator::SysOperator;
use galaxy_ops::system::pack::{pack_system_with_files, select_package_files};
use galaxy_ops::system::{SysKind, SysValuePaths};
use galaxy_ops::types::{LocalizeOptions, RefUpdateable};
use orion_infra::path::ensure_path;
use orion_variate::update::DownloadOptions;
use orion_vars::vars::{EnvDict, EnvEvalable, OriginDict, ValueDict};

use crate::commands::common::DebugLogArgs;
use crate::commands::gx_dispatch::{self, FlowProbe};

/// 解析当前系统的值目录：若系统属于某个运维项目（父目录有 `ops-prj.yml` 且列出该系统），
/// 使用项目为该系统维护的 `values/<sys_name>`（客户值）；否则使用 `<sys>/values`。
fn resolve_sys_value_path(sys_dir: &Path) -> SysValuePaths {
    match galaxy_ops::ops_prj::project::owner_project_value_dir(sys_dir) {
        Some(dir) => SysValuePaths::from(dir),
        None => SysValuePaths::from(sys_dir.to_path_buf()).join(VALUE_DIR),
    }
}

/// 已加载的模块视图：值比对与文件比对共用**一次**加载。
struct SysModuleView {
    name: String,
    /// 模块内容目录（`sys/<model>/mods/<mod>`，或旧布局）。
    root: PathBuf,
    mm: MMOperator,
}

/// 路径比较：忽略重复分隔符/尾随分隔符（`components()` 归一化）。
fn same_path(a: &Path, b: &Path) -> bool {
    a.components().eq(b.components())
}

// === 参数定义 ===

#[derive(Debug, Args, Getters)]
pub struct SysNewArgs {
    #[arg(
        short,
        long,
        help = "系统名称 (System name): 字母数字，可包含连字符和下划线\nalphanumeric with hyphens/underscores"
    )]
    pub(crate) name: String,

    #[arg(
        long,
        help = "系统部署类型 (System kind): gxl | docker-compose\n不指定时交互式选择。gxl=模块化 GXL 工作流系统; docker-compose=声明式 docker compose 系统"
    )]
    pub(crate) kind: Option<String>,
}

#[derive(Debug, Args, Getters)]
pub struct SysResolveArgs {
    #[clap(flatten)]
    pub debug_log: DebugLogArgs,

    #[arg(short, long, help = "force refetch", default_value = "false")]
    pub force: bool,
}

#[derive(Debug, Args, Getters)]
pub struct SysPackageArgs {
    #[clap(flatten)]
    pub debug_log: DebugLogArgs,

    #[arg(short, long, help = "update force", default_value = "false")]
    pub force: bool,

    #[arg(
        short,
        long = "output",
        help = "输出 tar.gz 路径 (默认: ../<name>-<version>.tar.gz)"
    )]
    pub output: Option<String>,

    /// 打当前目录**全部**（含制品与本地化产物，用于隔离网络交付）；默认只打 git 入库文件
    #[arg(long = "full", alias = "no-git", default_value_t = false)]
    pub full: bool,
}

#[derive(Debug, Args, Getters)]
pub struct SysLocalizeArgs {
    #[clap(flatten)]
    pub debug_log: DebugLogArgs,

    #[arg(long = "mod", help = "mod name")]
    pub module: Option<String>,

    #[arg(long, help = "只 localize，跳过 update（不解析/下载模块）")]
    pub only: bool,

    #[arg(
        long = "no-flow",
        help = "跳过可选的阶段 gx 流程（如 localize）；默认在 docker-compose 系统里按需执行"
    )]
    pub no_flow: bool,

    #[arg(
        long = "no-perms-check",
        help = "docker-compose 系统 localize 后跳过宿主 bind 挂载权限自检（只告警，不影响退出码）"
    )]
    pub no_perms_check: bool,
}

#[derive(Debug, Args, Getters)]
pub struct SysDiffArgs {
    #[clap(flatten)]
    pub debug_log: DebugLogArgs,

    #[arg(long, help = "以 JSON 输出（便于脚本消费）")]
    pub json: bool,

    #[arg(
        long,
        short = 'a',
        help = "显示全部键（含未变更 same）；默认只列 changed / added / removed"
    )]
    pub all: bool,
}

#[derive(Debug, Args, Getters)]
pub struct SysPermsArgs {
    #[clap(flatten)]
    pub debug_log: DebugLogArgs,

    #[arg(
        long,
        conflicts_with = "apply",
        help = "只检查（默认）：只 stat，未对齐时列出待修项并 exit≠0"
    )]
    pub check: bool,

    #[arg(
        long,
        help = "幂等修复：属主=部署账号、属组=容器 gid、模式按读写/只读对齐"
    )]
    pub apply: bool,

    #[arg(
        long,
        conflicts_with = "apply",
        help = "只做 compose 派生、只报**配置错误**（不 stat / 不判漂移，因此 macOS 也能跑）；\
                有错时 exit≠0。用于 CI：把“同一挂载源两种身份”这类错误在合并前拦住"
    )]
    pub config_only: bool,

    #[arg(long, help = "以 JSON 输出（便于 CI / 上层编排）")]
    pub json: bool,
}

#[derive(Debug, Args, Getters)]
pub struct SysBackupArgs {
    #[clap(flatten)]
    pub debug_log: DebugLogArgs,

    #[arg(
        short,
        long = "output",
        help = "输出归档路径（默认：../<系统目录名>-backup-<时间戳>.tar.gz）"
    )]
    pub output: Option<String>,

    #[arg(
        long,
        default_value_t = 10,
        help = "保留最近 N 份备份（默认 10；0 = 不清理）"
    )]
    pub keep: usize,

    #[arg(long, help = "以 JSON 输出（便于脚本消费）")]
    pub json: bool,
}

#[derive(Debug, Args, Getters)]
pub struct SysRestoreArgs {
    #[clap(flatten)]
    pub debug_log: DebugLogArgs,

    #[arg(help = "备份归档 (.tar.gz) 路径；配合 --latest 时可省略")]
    pub archive: Option<String>,

    #[arg(
        long,
        conflicts_with = "archive",
        help = "从默认备份目录（系统目录上一级）取最新一份 <目录名>-backup-*.tar.gz"
    )]
    pub latest: bool,

    #[arg(long, help = "只列出归档内容，不落地")]
    pub list: bool,

    #[arg(long, help = "预演：解包校验但不改动现场")]
    pub dry_run: bool,
}

#[derive(Debug, Parser)]
pub enum SysCmd {
    /// 创建新的系统操作符 (Create New System Operator)
    #[command(
        about = "创建新的系统维护器 (Create New System Operator)",
        long_about = "使用给定的名称创建新的系统规范。这将初始化一个新的系统目录结构，其中包含所有必要的配置文件和模板。\n\
                     Create a new system specification with the given name. This will initialize a new system directory structure with all necessary configuration files and templates."
    )]
    New(SysNewArgs),

    /// 解析系统定义 (Resolve System Definition)
    #[command(
        about = "解析系统定义 (Resolve System Definition)",
        alias = "update",
        long_about = "解析系统的声明式定义：按 `sys/mod_list.yml` 各模块的 `addr` 把它们取到新布局 \
                     `sys/<model>/mods/<mod>/`、解析模块/系统依赖，并把模块变量 ⊕ 系统 `sys/setting/vars.yml` \
                     变量聚合写成 `sys/merged_vars.yml`（解析结果，需入库）；同时刷新 `values/sys_value.yml` 注释模板。\n\
                     只动定义与磁盘内容：不生成 `.env`（用 `sys localize`）、不碰运行中的服务（用 `gops run`）。\n\
                     （旧名 `update` 仍可用。）"
    )]
    Resolve(SysResolveArgs),

    /// 打包系统 (Package System)
    #[command(
        about = "打包系统 (Package System)",
        long_about = "先更新系统（解析模块变量并生成 merged_vars.yml），再打包为可交付的 .tar.gz。\n\
                     Update the system first (resolve module variables and generate merged_vars.yml), then package it into a deliverable .tar.gz."
    )]
    Package(SysPackageArgs),

    /// 为环境本地化系统配置 (Localize System Configuration for Environment)
    #[command(
        about = "为环境本地化系统配置 (Localize System Configuration for Environment)",
        long_about = "基于环境特定值为系统生成本地化配置文件。适用于将系统配置适配到不同的部署环境。\n\
                     Generate localized configuration files for the system based on environment-specific values. Useful for adapting system configurations to different deployment environments."
    )]
    Localize(SysLocalizeArgs),

    /// 展示系统值变更 / 值总览 (Show System Value Diff)
    #[command(
        about = "展示系统值变更 / 值总览 (Show System Value Diff)",
        long_about = "只读展示：比对系统默认值与客户覆盖后的生效值，列出每个键的初始值、生效值、来源与可变性。\n\
                     默认只列变更项（changed / added / removed）；`--all` 列出系统层与各模块小节的全部键\n\
                     （含 same，标题改为「值总览」并带上变更数）。文件覆盖节始终只列差异（新增 / 替换）。\n\
                     `--json` 输出机器可读结果（同样受 `--all` 影响）。\n\
                     Usage: gops sys diff [--json] [--all]"
    )]
    Diff(SysDiffArgs),

    /// 宿主 bind 挂载权限自检 / 修复 (Check / Align Host Permissions)
    #[command(
        about = "宿主 bind 挂载权限自检 / 修复 (Check / Align Host Permissions)",
        long_about = "从 `docker compose config` 派生 bind 挂载的宿主属主/权限，只处理系统根内的 source，\n\
                     不碰 named volume、不跟随符号链接、容器自建的文件不动。\n\
                     `--check`（默认）只 stat；`--apply` 幂等修复。仅 Linux 生效。\n\
                     Usage: gops sys perms [--check|--apply] [--json]"
    )]
    Perms(SysPermsArgs),

    /// 备份当前系统现场态 (Backup System Site State)
    #[command(
        about = "备份当前系统现场态 (Backup System Site State)",
        long_about = "按当前系统 `sys-prj.yml: backup` 声明收集现场态到一个归档（含 sha256 清单），\
                     默认落到上一级目录 `<系统目录名>-backup-<时间戳>.tar.gz`，并保留最近 `--keep` 份。\
                     含私钥/凭据的条目会被点名；恢复用 `gops sys restore`。\
                     Usage: gops sys backup [--output <path>] [--keep 10] [--json]"
    )]
    Backup(SysBackupArgs),

    /// 恢复当前系统现场态 (Restore System Site State)
    #[command(
        about = "恢复当前系统现场态 (Restore System Site State)",
        long_about = "把 `gops sys backup`（或兼容的）归档合并回当前系统目录：先解到临时目录再覆盖。\
                     `--latest` 取默认备份目录里最新一份；`--list` 只列内容；`--dry-run` 解包校验不改现场。\
                     恢复后若为 Linux docker-compose 系统，会自动对齐宿主 bind 挂载权限。\
                     Usage: gops sys restore <archive> | --latest [--list] [--dry-run]"
    )]
    Restore(SysRestoreArgs),
}

// === DfxArgsGetter 实现 ===

impl DfxArgsGetter for SysNewArgs {
    fn debug_level(&self) -> usize {
        0
    }
    fn log_setting(&self) -> Option<String> {
        None
    }
}

impl DfxArgsGetter for SysResolveArgs {
    fn debug_level(&self) -> usize {
        self.debug_log.debug_level()
    }
    fn log_setting(&self) -> Option<String> {
        self.debug_log.log_setting()
    }
}

impl DfxArgsGetter for SysPackageArgs {
    fn debug_level(&self) -> usize {
        self.debug_log.debug_level()
    }
    fn log_setting(&self) -> Option<String> {
        self.debug_log.log_setting()
    }
}

impl DfxArgsGetter for SysLocalizeArgs {
    fn debug_level(&self) -> usize {
        self.debug_log.debug_level()
    }
    fn log_setting(&self) -> Option<String> {
        self.debug_log.log_setting()
    }
}
impl DfxArgsGetter for SysDiffArgs {
    fn debug_level(&self) -> usize {
        self.debug_log.debug_level()
    }
    fn log_setting(&self) -> Option<String> {
        self.debug_log.log_setting()
    }
}

impl DfxArgsGetter for SysPermsArgs {
    fn debug_level(&self) -> usize {
        self.debug_log.debug_level()
    }
    fn log_setting(&self) -> Option<String> {
        self.debug_log.log_setting()
    }
}

impl DfxArgsGetter for SysBackupArgs {
    fn debug_level(&self) -> usize {
        self.debug_log.debug_level()
    }
    fn log_setting(&self) -> Option<String> {
        self.debug_log.log_setting()
    }
}

impl DfxArgsGetter for SysRestoreArgs {
    fn debug_level(&self) -> usize {
        self.debug_log.debug_level()
    }
    fn log_setting(&self) -> Option<String> {
        self.debug_log.log_setting()
    }
}

// === 命令处理器 ===

pub struct SysCommandHandler;

impl SysCommandHandler {
    /// 交互式选择系统部署类型；测试环境默认 gxl，避免交互卡住。
    fn ia_kind() -> MainResult<SysKind> {
        if std::env::var("TEST_MODE").is_ok() {
            return Ok(SysKind::Gxl);
        }
        let options = vec!["gxl".to_string(), "docker-compose".to_string()];
        let index = Select::new()
            .with_prompt("请选择部署类型:")
            .items(&options)
            .interact()
            .unwrap();
        Ok(if index == 0 {
            SysKind::Gxl
        } else {
            SysKind::DockerCompose
        })
    }

    fn ia_model_std() -> MainResult<ModelSTD> {
        let support_models = ModelSTD::support();
        let options: Vec<String> = support_models
            .iter()
            .map(|model| format!("{model}"))
            .collect();

        // 检查是否在测试环境中
        if std::env::var("TEST_MODE").is_ok() {
            // 在测试环境中，自动选择第一个支持的模式
            if let Some(first_model) = support_models.first() {
                return Ok(first_model.clone());
            } else {
                return Ok(ModelSTD::from_cur_sys());
            }
        }

        let index = Select::new()
            .with_prompt("请选择系统型号配置:")
            .items(&options)
            .interact()
            .unwrap();
        if index < support_models.len() {
            Ok(support_models[index].clone())
        } else {
            Ok(ModelSTD::from_cur_sys()) // 兜底处理
        }
    }

    pub async fn handle_new(args: SysNewArgs) -> MainResult<()> {
        let current_dir = std::env::current_dir().expect("无法获取当前目录");
        let new_prj = current_dir.join(args.name());
        // 支持目录已存在：只补齐缺失的骨架文件，不覆盖已有文件
        ensure_path(&new_prj).source_resource()?;

        // 部署类型：显式 --kind 优先，否则交互式选择
        let kind = match args.kind() {
            Some(k) => parse_kind(k.as_str()),
            None => Self::ia_kind()?,
        };
        // docker-compose 无目标型号；gxl 才交互选择型号
        let spec = match kind {
            SysKind::DockerCompose => {
                SysOperator::make_new_docker(&new_prj, args.name()).err_conv()?
            }
            SysKind::Gxl => {
                let model = Self::ia_model_std()?;
                SysOperator::make_new(&new_prj, args.name(), model).err_conv()?
            }
        };
        spec.with_kind(kind).save().err_conv()?;
        Ok(())
    }

    pub async fn handle_resolve(args: SysResolveArgs) -> MainResult<()> {
        let current_dir = std::env::current_dir().expect("无法获取当前目录");
        galaxy_ops::infra::configure_dfx_logging(&args);

        let options = DownloadOptions::from((args.force, ValueDict::default()));
        let operator = SysOperator::load(&current_dir).err_conv()?;
        let accessor = galaxy_ops::accessor::accessor_for_default();
        let val_path = resolve_sys_value_path(&current_dir);

        operator
            .update_local(accessor, &current_dir, &options)
            .await
            .err_conv()?;
        // 初始化辅助值文件；同时生成 values/sys_value.yml 注释模板（可用变量已注释）
        operator.init_setting_value_in(val_path)?;
        Ok(())
    }

    pub async fn handle_package(args: SysPackageArgs) -> MainResult<()> {
        let current_dir = std::env::current_dir().expect("无法获取当前目录");
        galaxy_ops::infra::configure_dfx_logging(&args);

        // 1. 先解析变量（生成 sys/merged_vars.yml），保证交付包可被 prj import 完整导入
        let options = DownloadOptions::from((args.force, ValueDict::default()));
        let operator = SysOperator::load(&current_dir).err_conv()?;
        let accessor = galaxy_ops::accessor::accessor_for_default();
        operator
            .update_local(accessor, &current_dir, &options)
            .await
            .err_conv()?;

        // 生成交付锁：记录系统版本、模块引用、值指纹与**包内文件清单**（随交付包分发，
        // 可复现、可回滚；也是下一次 `prj sync` 清理旧版本残渣的依据）。
        // 清单必须与打包使用**同一份**文件选择，先选一遍再写锁、再打包。
        let use_git = !args.full;
        let files = select_package_files(
            &current_dir,
            use_git,
            operator.conf().pkg_include(),
            operator.conf().pkg_exclude(),
        )
        .err_conv()?;
        let lock = DeliverLock::build_with_files(&current_dir, &files).err_conv()?;
        lock.save(&current_dir).err_conv()?;
        println!(
            "交付锁已生成: {}",
            DeliverLock::path(&current_dir).display()
        );

        // 2. 确定输出路径与版本
        let name = operator.sys_spec().define().name().clone();
        let version = read_version(&current_dir);
        let out_path = match &args.output {
            Some(p) => PathBuf::from(p),
            None => current_dir
                .parent()
                .map(|p| p.join(format!("{name}-{version}.tar.gz")))
                .unwrap_or_else(|| PathBuf::from(format!("{name}-{version}.tar.gz"))),
        };

        // 3. 打包：默认只含 git 入库文件（不含制品）；`--full` 打整目录（含制品，用于隔离网络）。
        //    两种模式都排除 `sys-prj.yml` 的 `pkg_exclude:` 节（旧名 `ignore`）；
        //    `pkg_include:` 额外补入（主要默认模式，补未被 git 跟踪的生成物；exclude 优先）。
        //    用第 1 步选好的同一份清单打包，不再重算一遍。
        pack_system_with_files(&current_dir, &out_path, &files)?;
        println!("系统已打包: {}", out_path.display());
        Ok(())
    }

    pub async fn handle_localize(args: SysLocalizeArgs) -> MainResult<()> {
        let current_dir = std::env::current_dir().expect("无法获取当前目录");
        Self::localize_in(&current_dir, &args, false).await
    }

    /// 在**指定系统目录**上跑 `sys localize`（`gops prj upgrade` 的事务用；CWD 版走 [`handle_localize`]）。
    ///
    /// `strict_flow = true`：本地流程因 **gx 不可用**而跑不了时直接报错（升级事务必须如此，
    /// 否则会在 `up` 阶段才炸，且现场停在“代码已换、配置没重渲”）。
    pub(crate) async fn localize_in(
        dir: &Path,
        args: &SysLocalizeArgs,
        strict_flow: bool,
    ) -> MainResult<()> {
        galaxy_ops::infra::configure_dfx_logging(args);

        let spec = SysOperator::load(dir).err_conv()?;
        let val_path = resolve_sys_value_path(dir);

        // 默认：无条件先重解析变量（改 `sys/setting/vars.yml` 后一条命令即生效）。
        // `--only` 跳过解析，直接用现有 `sys/merged_vars.yml`。
        if !args.only {
            let options = DownloadOptions::from((false, ValueDict::default()));
            let accessor = galaxy_ops::accessor::accessor_for_default();
            spec.update_local(accessor, dir, &options)
                .await
                .err_conv()?;
        }
        // 确保本地化值文件存在（生成 sys_value.yml 注释模板）；变量未解析时会报错
        spec.init_setting_value_in(val_path.clone())?;

        // 合并顺序与“初始层 / 生效层”的划分集中在此，供 diff 与 localize 共用。
        let (initial, dict) = Self::sys_value_layers(&spec, &val_path)?;
        // 系统层 + 各模块层（`sys/mod_list.yml`）：localize 会逐模块消费 `values/<mod>/`
        let sys_rows = Self::value_rows(&initial, &dict, false);
        let modules = Self::sys_modules(&spec);
        let mut module_rows = Self::module_value_changes(&modules, &val_path, &dict, false)?;
        if let Some(only) = &args.module {
            module_rows.retain(|(name, _)| name == only);
        }

        let no_flow = args.no_flow;
        let debug = args.debug_level();

        // 与写 `.env` **完全一致**的值（同一份 evaled 字典，含 `${VAR}` 展开）：先算好，
        // 供随后的阶段流程注入子进程。
        let options = LocalizeOptions::new(dict).with_only_mod(args.module.clone());
        let stage_env = galaxy_ops::project::env_pairs(options.evaled_value());

        spec.localize(val_path, options).await.err_conv()?;

        // 可选阶段扩展点：内置 localize（写 .env）完成后，若项目定义了同名 gx 流程则执行。
        // 当前只对 docker-compose 生效；机制与阶段名无关，见 `run_stage_flow`。
        if !no_flow {
            Self::run_stage_flow(
                spec.kind(),
                &gx_dispatch::gx_bin_path(),
                "localize",
                debug,
                &stage_env,
                dir,
                strict_flow,
            )
            .await?;
        }
        Self::print_value_changes(&sys_rows, &module_rows, false);

        // 变量定义（`sys/setting/vars.yml` 等）比已解析结果新 —— 常见于 `--only` 跳过了解析。
        // 一行 WARN，避免“改了定义没重新解析”被静默（原 `sys check` 唯一有效的那块）。
        // 纯告警：取不到 mtime 等异常不应让一次成功的 localize 失败。
        if spec.has_resolved_vars() && spec.vars_need_resolve().unwrap_or(false) {
            println!(
                "[WARN] 变量定义（sys/setting/vars.yml 等）比 sys/merged_vars.yml 更新，可能尚未重新解析；\
                 去掉 `--only`，或运行 `gops sys resolve` 使其生效。"
            );
        }

        // 生命周期钩子：docker-compose 系统 localize 后做一次宿主 bind 挂载权限**自检**。
        // 只告警、不静默 chown（修复是显式动作 `gops sys perms --apply`），也不改变退出码。
        if !args.no_perms_check && matches!(spec.kind(), SysKind::DockerCompose) {
            Self::warn_perms_drift(dir);
        }
        Ok(())
    }

    /// 仅告警的权限自检（供 `sys localize` 生命周期使用）。
    ///
    /// 告警一律走 **stderr**：`sys localize` 的 stdout 是既有的值/文件变更表，
    /// 自检是旁路信息，不应污染它（也不应影响脚本对 stdout 的断言）。
    fn warn_perms_drift(dir: &Path) {
        if !cfg!(target_os = "linux") {
            return;
        }
        match galaxy_ops::system::perms::run_with_conf(dir, false) {
            Ok(report) => {
                if !report.errors.is_empty() {
                    eprintln!(
                        "[WARN] 宿主 bind 挂载有 {} 项无法靠改权限解决（配置或宿主预置），\
                         按 `gops sys perms` 的 [FAIL] 处理（`--no-perms-check` 关闭本检查）",
                        report.errors.len()
                    );
                } else if !report.is_ok() {
                    eprintln!(
                        "[WARN] 宿主 bind 挂载权限未对齐：{} 项待修，{} 项失败；\
                         运行 `gops sys perms --apply` 修复（`gops sys perms` 查看明细，\
                         `--no-perms-check` 关闭本检查）",
                        report.pending(),
                        report.failed()
                    );
                }
                for warning in &report.warnings {
                    eprintln!("[WARN] {warning}");
                }
            }
            Err(err) => eprintln!(
                "[WARN] 宿主权限自检跳过：{}",
                galaxy_ops::error::user_message(&err)
            ),
        }
    }

    /// 复现 `sys localize` 的层合并：
    /// - 初始层 = 系统默认值（`sys/merged_vars.yml` 的 `immutable:` + `system:` 段，`origin=sys-defaults`）；
    /// - 生效层 = 初始层 ⊕ `values/sys_value.yml`(`sys-setting`) ⊕ `values/value.yml`(`customer`)。
    ///
    /// 返回的均为**未展开**值，直接可比对；初始层保留 mutability（`OriginDict::from(VarCollection)`），
    /// 覆盖层沿用基线的 mutability，因此表里的 `MUTABILITY` 列能反映变量是否允许被站点覆盖。
    fn sys_value_layers(
        spec: &SysOperator,
        val_path: &SysValuePaths,
    ) -> MainResult<(OriginDict, OriginDict)> {
        let initial =
            OriginDict::from(spec.system_default_vars().err_conv()?).with_origin("sys-defaults");
        let mut dict = initial.clone();

        let value_file = val_path.sys_value_file();
        if value_file.exists() {
            let sys_dict = galaxy_ops::project::value_layer_origin(
                load_value_file(&value_file)?,
                "sys-setting",
                &dict,
            );
            dict.merge(&sys_dict);
        }

        let user_value_file = val_path.root().join(USER_VALUE_FILE);
        if user_value_file.exists() {
            let user_dict = galaxy_ops::project::value_layer_origin(
                load_value_file(&user_value_file)?,
                "customer",
                &dict,
            );
            dict.merge(&user_dict);
        }
        Ok((initial, dict))
    }

    /// 统一的变更呈现：`json` 为真输出 JSON；否则无变更打 `[OK]`、有变更分范围打印表格。
    fn print_value_changes(
        sys_rows: &[report::ValueRow],
        modules: &[(String, Vec<report::ValueRow>)],
        json: bool,
    ) {
        Self::print_sys_diff(sys_rows, modules, &[], json, false);
    }

    /// 打印值行（系统层 + 各模块）+ 文件覆盖。
    ///
    /// `all` 为真时表内保留 `same` 行（标题改为“值总览”）；`false` 时只打印差异。
    fn print_sys_diff(
        sys_rows: &[report::ValueRow],
        modules: &[(String, Vec<report::ValueRow>)],
        files: &[(String, Vec<report::FileRow>)],
        json: bool,
        all: bool,
    ) {
        if json {
            println!("{}", report::render_sys_diff_json(sys_rows, modules, files));
            return;
        }
        let color = report::use_color();
        let has_file = files.iter().any(|(_, rows)| !rows.is_empty());
        // `--all` 时 `same` 行也算有行可展示，零变更系统不会落进 `[OK]` 分支。
        let no_value_rows = report::groups_all_empty(
            std::iter::once(sys_rows).chain(modules.iter().map(|(_, rows)| rows.as_slice())),
        );
        if no_value_rows && !has_file {
            println!("[OK] 值无覆盖（全部取系统默认值）");
            return;
        }
        if !sys_rows.is_empty() {
            println!("{}", report::value_section_title("[sys]", sys_rows, all));
            print!("{}", report::render_table(sys_rows, color));
        }
        for (name, rows) in modules {
            if rows.is_empty() {
                continue;
            }
            println!(
                "{}",
                report::value_section_title(&format!("[mod: {name}]"), rows, all)
            );
            print!("{}", report::render_table(rows, color));
        }
        for (target, rows) in files {
            report::print_file_rows(target, rows);
        }
    }

    /// 取参与呈现的值行（供 diff / localize 复用）。
    ///
    /// `include_same = false`（localize、默认 diff）只留 changed / added / removed；
    /// `true`（`--all`）连 `same` 一并返回。
    fn value_rows(
        initial: &OriginDict,
        effective: &OriginDict,
        include_same: bool,
    ) -> Vec<report::ValueRow> {
        report::diff_layers(initial, effective)
            .into_iter()
            .filter(|r| include_same || r.state() != report::ValueState::Same)
            .collect()
    }

    /// 加载系统内各模块（`sys/mod_list.yml`）的内容；值/文件比对共用，避免重复加载。
    fn sys_modules(spec: &SysOperator) -> Vec<SysModuleView> {
        let mut out = Vec::new();
        for mref in spec.sys_spec().mod_list().mods() {
            if !mref.is_enable() {
                continue;
            }
            let Some(root) = mref.content_dir().cloned() else {
                eprintln!(
                    "[WARN] 模块 {} 尚无内容（未下载？先 `gops sys resolve`）；跳过",
                    mref.name()
                );
                continue;
            };
            match mref.get_target_spec() {
                Ok(Some(mm)) => out.push(SysModuleView {
                    name: mref.name().clone(),
                    root,
                    mm,
                }),
                Ok(None) => {}
                Err(e) => eprintln!("[WARN] 模块 {} 加载失败：{e}；跳过", mref.name()),
            }
        }
        out
    }

    /// 各模块的值变更。
    ///
    /// 初始层 = 模块默认值（`sys/<model>/mods/<mod>/vars.yml`，`mod-default`）；
    /// 生效层 = 默认值 ⊕ `values/<mod>/value.yml`(`mod-cust`) ⊕ `values/<mod>/mod_value.yml`(`mod-setting`)
    ///          ⊕ 系统层 `sys_dict`（按其自身 origin 并入，只影响同名键）。
    ///
    /// 与 `ModuleSpecRef::sys_localize` 的消费路径一致（见 `src/module/refs.rs`）。
    fn module_value_changes(
        modules: &[SysModuleView],
        val_path: &SysValuePaths,
        sys_dict: &OriginDict,
        include_same: bool,
    ) -> MainResult<Vec<(String, Vec<report::ValueRow>)>> {
        let mut out = Vec::new();
        for m in modules {
            let mod_root = val_path.root().join(&m.name);
            let (initial, effective) =
                galaxy_ops::project::mod_value_layers(m.mm.vars(), &mod_root, sys_dict.clone())?;
            out.push((
                m.name.clone(),
                Self::value_rows(&initial, &effective, include_same),
            ));
        }
        Ok(out)
    }

    /// 文件覆盖层：`sys/setting/<mod>/**` 相对模块 `<mod>/spec/**` 的**新增 / 替换**。
    ///
    /// localize 会把 setting 层渲染进模块的 `local/`（模块自身的 `spec/` 也渲染进去），
    /// 所以「setting 覆盖了模块默认的哪些文件」就是这个系统的**文件级配置差异**。
    /// 纯路径 + 内容比对：不需要渲染，也不依赖上一次 localize 的磁盘状态。
    fn sys_file_overrides(
        modules: &[SysModuleView],
        spec: &SysOperator,
        evaled: &ValueDict,
    ) -> Vec<(String, Vec<report::FileRow>)> {
        let mut out = Vec::new();
        for (entry, ms) in spec.sys_spec().setting().list().dicts() {
            if !*ms.enable() {
                continue;
            }
            // 路径模板（`${GXL_PRJ_ROOT}` 等）需用展开后的值
            let lv = ms.localize().clone().env_eval(evaled);
            let src_dir = PathBuf::from(lv.src());
            let dst_dir = PathBuf::from(lv.dst());
            let Some(mod_root) = dst_dir.parent() else {
                continue;
            };
            if !src_dir.is_dir() {
                eprintln!(
                    "[WARN] setting 条目 {entry} 的源目录不存在：{}；跳过其文件覆盖",
                    src_dir.display()
                );
                continue;
            }
            // 与 localize 一致：只比较模块 `spec/` 中真正会被渲染的文件
            // （应用模块 `setting.yml` 的 include/exclude）
            let tpl = modules
                .iter()
                .find(|m| same_path(&m.root, mod_root))
                .and_then(|m| m.mm.setting().as_ref())
                .and_then(|s| s.localize().clone())
                .and_then(|x| x.templatize_path().clone())
                .map(|x| x.export_paths(mod_root))
                .unwrap_or_default();
            let keep = |p: &Path| tpl.is_include(p) && !tpl.is_exclude(p);
            let base = report::snapshot_tree_filtered(&mod_root.join(SPEC_DIR), &keep);
            let overlay = report::snapshot_tree(&src_dir);
            let rows = report::diff_files(&base, &overlay);
            out.push((
                format!(
                    "{} ← {}",
                    report::display_path(&dst_dir),
                    report::display_path(&src_dir)
                ),
                rows,
            ));
        }
        out
    }

    pub async fn handle_backup(args: SysBackupArgs) -> MainResult<()> {
        galaxy_ops::infra::configure_dfx_logging(&args);
        let current_dir = std::env::current_dir().source_resource()?;
        let output = args.output.as_deref().map(PathBuf::from);
        let report = backup_system_root(&current_dir, output.as_deref(), args.keep).err_conv()?;

        if args.json {
            let entries: Vec<_> = report
                .entries
                .iter()
                .map(|entry| {
                    serde_json::json!({
                        "path": entry.path,
                        "size": entry.size,
                        "sha256": entry.sha256,
                        "secret": entry.secret,
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::json!({
                    "archive": report.archive,
                    "total_bytes": report.total_bytes(),
                    "entries": entries,
                    "pruned": report.pruned,
                })
            );
            return Ok(());
        }

        println!(
            "备份完成 → {}（{} 项，共 {} 字节）",
            report.archive.display(),
            report.entries.len(),
            report.total_bytes()
        );
        for entry in &report.entries {
            println!("  {}  {}  {}", entry.sha256, entry.size, entry.path);
        }
        let secrets: Vec<&str> = report.secret_entries().map(|e| e.path.as_str()).collect();
        if !secrets.is_empty() {
            println!("  ⚠ 含私钥/凭据 {} 项，请离机安全保管：", secrets.len());
            for path in secrets {
                println!("    {path}");
            }
        }
        for old in &report.pruned {
            println!("  清理过期份：{}", old.display());
        }
        println!("恢复命令：gops sys restore {}", report.archive.display());
        Ok(())
    }

    pub async fn handle_restore(args: SysRestoreArgs) -> MainResult<()> {
        galaxy_ops::infra::configure_dfx_logging(&args);
        let current_dir = std::env::current_dir().source_resource()?;
        let archive = if args.latest {
            latest_system_backup(&current_dir)?
        } else if let Some(path) = args.archive.as_deref() {
            PathBuf::from(path)
        } else {
            return Err(galaxy_ops::error::MainReason::logic_detail(
                "需要指定备份归档，或使用 --latest 取最新一份",
            ));
        };

        if args.list {
            for path in list_archive(&archive).err_conv()? {
                println!("{path}");
            }
            return Ok(());
        }

        let sys_prj = current_dir.join("sys-prj.yml");
        if !sys_prj.is_file() {
            return Err(galaxy_ops::error::MainReason::logic_detail(format!(
                "当前目录不是系统根（缺少 {}）：请先 cd 到要恢复的系统目录",
                sys_prj.display()
            )));
        }

        let report = restore(&current_dir, &archive, args.dry_run).err_conv()?;
        if report.dry_run {
            println!(
                "预演（未改动现场）→ {}（将还原 {} 个顶层条目：{}）",
                report.root.display(),
                report.entries.len(),
                report.entries.join("、")
            );
        } else {
            println!(
                "已还原 → {}（{} 个顶层条目：{}）",
                report.root.display(),
                report.entries.len(),
                report.entries.join("、")
            );
            // 恢复会把备份里的文件按解包账号落地；bind 挂载的非 root 容器可能读/写不了。
            crate::commands::prj_cmd::apply_sys_perms(&current_dir);
        }
        Ok(())
    }

    pub async fn handle_diff(args: SysDiffArgs) -> MainResult<()> {
        galaxy_ops::infra::configure_dfx_logging(&args);
        let current_dir = std::env::current_dir().expect("无法获取当前目录");

        let spec = SysOperator::load(&current_dir).err_conv()?;
        let val_path = resolve_sys_value_path(&current_dir);
        let (initial, effective) = Self::sys_value_layers(&spec, &val_path)?;
        let sys_rows = Self::value_rows(&initial, &effective, args.all);
        let modules = Self::sys_modules(&spec);
        let module_rows = Self::module_value_changes(&modules, &val_path, &effective, args.all)?;
        // 文件覆盖的路径模板需展开（`${GXL_PRJ_ROOT}` 等）
        let evaled = effective
            .clone()
            .env_eval(&EnvDict::default())
            .export_dict();
        let file_rows = Self::sys_file_overrides(&modules, &spec, &evaled);
        Self::print_sys_diff(&sys_rows, &module_rows, &file_rows, args.json, args.all);
        Ok(())
    }

    pub async fn handle_perms(args: SysPermsArgs) -> MainResult<()> {
        galaxy_ops::infra::configure_dfx_logging(&args);
        let current_dir = std::env::current_dir().expect("无法获取当前目录");

        // `--config-only`：**配置事实，与平台无关**。
        // 放平台门禁之前：正因为 macOS 上 `--check` 整段跳过，这类错误才会拖到
        // Linux 部署（localize ⑥ / 升级回滚）才暴露。
        if args.config_only {
            let check = galaxy_ops::system::perms::config_check(&current_dir)?;
            // 派生期的告警必须打出来：CI 上镜像永远没拉，**身份解析不出的服务会被跳过**，
            // 不说就是“静默少查了一半”。
            for warning in &check.warnings {
                println!("[WARN] {warning}");
            }
            if check.errors.is_empty() {
                println!(
                    "[OK] bind 挂载身份契约：无配置错误（已校验 {} 个挂载）",
                    check.mounts
                );
                return Ok(());
            }
            for err in &check.errors {
                println!("[FAIL] {err}");
            }
            println!(
                "结论: {} 项配置错误（看 `gops sys perms --check` 明细）",
                check.errors.len()
            );
            std::process::exit(1);
        }

        // 只在 Linux 生效：macOS / OrbStack 的 bind 挂载不会遇到“不改变属主”的 Linux 行为，
        // 而且本地测试机不应该因为跑 `sys perms` 去改宿主属主。
        let report = if cfg!(target_os = "linux") {
            galaxy_ops::system::perms::run_with_conf(&current_dir, args.apply)?
        } else {
            galaxy_ops::system::perms::PermsReport::skipped(
                &current_dir,
                "只在 Linux 上生效（macOS / OrbStack 跳过）",
            )
        };

        if args.json {
            println!("{}", report.to_json());
        } else {
            print!("{}", report.render_text());
        }
        // 管道下 stdout 是块缓冲：exit 前先落盘，避免报告丢掉。
        use std::io::Write as _;
        let _ = std::io::stdout().flush();

        if report.exit_code() != 0 {
            std::process::exit(1);
        }
        Ok(())
    }

    /// 阶段扩展点：内置动作完成后，若项目定义了**同名 gx 流程**则执行。
    ///
    /// 机制与阶段名无关（`flow_name` 由调用方给出，如 `localize`）；当前**只对
    /// `kind: docker-compose` 开放**——策略集中在此处，后续要对 `install`/`start`/…
    /// 或 gxl 放开，只改这里的判断与调用点即可。
    ///
    /// 判定依赖 galaxy-flow `>= 0.14` 的 `gx run --exists`（**确定性**，不靠试跑猜
    /// 退出码）：存在则 `gx run <flow>`；不存在/不可判定则**跳过**（零行为变化、gx 可选）。
    /// `env_pairs` 里是合并后的配置，作为进程环境变量注入子进程，使流程能读到刚合并的值。
    /// `cwd` 是**要在哪个目录**跑流程：`gx` 按工作目录解析工程，目录可变时（`prj upgrade`）
    /// 不正确传递就会探测/执行到错的地方。
    async fn run_stage_flow(
        kind: SysKind,
        gx_path: &str,
        flow_name: &str,
        debug: usize,
        env_pairs: &[(String, String)],
        cwd: &Path,
        strict_flow: bool,
    ) -> MainResult<()> {
        if !matches!(kind, SysKind::DockerCompose) {
            return Ok(());
        }
        // 探测逻辑与 `gops run diagnose` 共用一处（`gx_dispatch::probe_flow`）：
        // 三态必须分开，否则「gx 缺失」会被当成「没有这个流程」静默跳过。
        match gx_dispatch::probe_flow(gx_path, flow_name, cwd) {
            FlowProbe::Exists => {}
            FlowProbe::Absent(reason) => {
                // compose 项目本来就可以没有流程：默认静默，`-d 1` 给出细节。
                if debug >= 1 {
                    eprintln!("skip stage flow '{flow_name}': {reason}");
                }
                return Ok(());
            }
            FlowProbe::Unavailable(reason) => {
                // gx 不可用 ≠ 没有流程。`prj upgrade` 的事务（strict）必须当场失败：
                // 放过它只会在 `up` 阶段炸，且现场停在“代码已换、配置没重渲”。
                if strict_flow {
                    return Err(format!(
                        "阶段流程 `{flow_name}` 未执行：{reason}；\
                         项目声明了本地流程但 gx 不可用（检查 HOME / PATH / gx 版本；\
                         确实不需要流程时用 `--no-flow`）"
                    ))
                    .source_logic()?;
                }
                // 交互式 `sys localize`：保持可选，但**不再静默**。
                eprintln!("WARN: 跳过阶段流程 `{flow_name}`：{reason}（gx 不可用）");
                return Ok(());
            }
        }
        println!("run stage flow: gx run {flow_name}");
        // 与 gxl 分派共用同一入口（`-e default`，因为 compose 系统没有可选的 env）。
        gx_dispatch::run_gx_flow(
            gx_path,
            "default",
            debug,
            None,
            flow_name,
            env_pairs,
            Some(cwd),
        )
        .await
    }

    pub async fn execute(cmd: SysCmd) -> MainResult<()> {
        match cmd {
            SysCmd::New(args) => Self::handle_new(args).await,
            SysCmd::Resolve(args) => Self::handle_resolve(args).await,
            SysCmd::Package(args) => Self::handle_package(args).await,
            SysCmd::Localize(args) => Self::handle_localize(args).await,
            SysCmd::Diff(args) => Self::handle_diff(args).await,
            SysCmd::Perms(args) => Self::handle_perms(args).await,
            SysCmd::Backup(args) => Self::handle_backup(args).await,
            SysCmd::Restore(args) => Self::handle_restore(args).await,
        }
    }
}

/// 在系统目录上一级找最新一份默认命名的系统备份 `<目录名>-backup-*.tar.gz`。
fn latest_system_backup(sys_root: &Path) -> MainResult<PathBuf> {
    let name = sys_root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("system");
    let prefix = format!("{name}-backup-");
    let dir = sys_root.parent().unwrap_or(sys_root);
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(dir)
        .source_resource()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|file| file.to_str())
                    .is_some_and(|file| file.starts_with(&prefix) && file.ends_with(".tar.gz"))
        })
        .collect();
    candidates.sort();
    candidates.pop().ok_or_else(|| {
        galaxy_ops::error::MainReason::logic_detail(format!(
            "{} 下没有找到 {}*.tar.gz 备份",
            dir.display(),
            prefix
        ))
    })
}

fn read_version(root: &Path) -> String {
    let version_file = root.join("version.txt");
    let version = std::fs::read_to_string(&version_file)
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "0.1.0".to_string());
    if version.is_empty() {
        "0.1.0".to_string()
    } else {
        version
    }
}

/// 把 `--kind` 的字符串解析为系统类型，未知值默认 Gxl。
fn parse_kind(s: &str) -> SysKind {
    match s {
        "docker-compose" | "compose" => SysKind::DockerCompose,
        _ => SysKind::Gxl,
    }
}

// === 测试 ===

#[cfg(test)]
mod tests {
    use super::*;
    use galaxy_ops::infra::{WorkDirWithLock, once_init_log};
    use tempfile::tempdir;

    // `TEST_MODE` 是**进程级**全局，测试间共享：只设、**不撤**。
    // 撤掉它会让并发跑的其它测试掉进交互式 `Select`（非 tty → panic），且 panic 会中毒
    // `WORKDIR_LOCK` → 连带一片测试失败。
    #[tokio::test]
    async fn test_sys_new_command() {
        once_init_log();
        let temp_dir = tempdir().unwrap();
        let _wd = WorkDirWithLock::change(temp_dir.path());

        unsafe {
            std::env::set_var("TEST_MODE", "true");
        }

        let args = SysNewArgs {
            name: "test_system".to_string(),
            kind: Some("gxl".to_string()),
        };

        let result = SysCommandHandler::handle_new(args).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_ia_model_std() {
        once_init_log();
        unsafe {
            std::env::set_var("TEST_MODE", "true");
        }

        let result = SysCommandHandler::ia_model_std();
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_execute_sys_commands() {
        once_init_log();
        let temp_dir = tempdir().unwrap();
        let _wd = WorkDirWithLock::change(temp_dir.path());
        unsafe {
            std::env::set_var("TEST_MODE", "true");
        }

        // 测试 new 命令
        let new_cmd = SysCmd::New(SysNewArgs {
            name: "test_system".to_string(),
            kind: Some("gxl".to_string()),
        });
        let result = SysCommandHandler::execute(new_cmd).await;
        assert!(result.is_ok());
    }

    #[test]
    fn test_sys_backup_and_restore_args_parse() {
        let backup = SysCmd::try_parse_from(["gops", "backup", "--keep", "3", "--json"])
            .expect("parse sys backup");
        match backup {
            SysCmd::Backup(args) => {
                assert_eq!(args.keep, 3);
                assert!(args.json);
                assert!(args.output.is_none());
            }
            other => panic!("unexpected: {other:?}"),
        }
        let restore = SysCmd::try_parse_from(["gops", "restore", "--latest", "--dry-run"])
            .expect("parse sys restore");
        match restore {
            SysCmd::Restore(args) => {
                assert!(args.latest);
                assert!(args.dry_run);
                assert!(args.archive.is_none());
            }
            other => panic!("unexpected: {other:?}"),
        }
        // 位置参数归档与 --latest 互斥。
        assert!(SysCmd::try_parse_from(["gops", "restore", "a.tar.gz", "--latest"]).is_err());
        let listed =
            SysCmd::try_parse_from(["gops", "restore", "a.tar.gz", "--list"]).expect("parse list");
        assert!(matches!(listed, SysCmd::Restore(_)));
    }

    #[test]
    fn test_sys_latest_backup_picks_newest_matching() {
        let temp_dir = tempdir().unwrap();
        let sys_dir = temp_dir.path().join("demo-stack");
        std::fs::create_dir_all(&sys_dir).unwrap();
        let older = temp_dir
            .path()
            .join("demo-stack-backup-20260101-000000.tar.gz");
        let newer = temp_dir
            .path()
            .join("demo-stack-backup-20260102-000000.tar.gz");
        let other = temp_dir
            .path()
            .join("other-stack-backup-20991231-000000.tar.gz");
        std::fs::write(&older, b"old").unwrap();
        std::fs::write(&newer, b"new").unwrap();
        std::fs::write(&other, b"other").unwrap();
        assert_eq!(latest_system_backup(&sys_dir).unwrap(), newer);
    }

    #[tokio::test]
    async fn test_sys_restore_refuses_directory_without_sys_prj() {
        once_init_log();
        let temp_dir = tempdir().unwrap();
        let _wd = WorkDirWithLock::change(temp_dir.path());
        let err = SysCommandHandler::handle_restore(SysRestoreArgs {
            debug_log: DebugLogArgs {
                debug: 0,
                log: None,
            },
            archive: Some("dummy.tar.gz".to_string()),
            latest: false,
            list: false,
            dry_run: false,
        })
        .await
        .expect_err("restore outside system root must fail");
        assert!(format!("{err}").contains("不是系统根"), "{err}");
    }

    #[tokio::test]
    async fn test_sys_backup_restore_round_trip_through_cli_handlers() {
        once_init_log();
        let temp_dir = tempdir().unwrap();
        let sys_dir = temp_dir.path().join("demo-stack");
        std::fs::create_dir_all(sys_dir.join("identity/cred/signing/roots")).unwrap();
        std::fs::create_dir_all(sys_dir.join("configs/cred")).unwrap();
        std::fs::write(
            sys_dir.join("sys-prj.yml"),
            "test_envs:\n  dep_root: ''\n  deps: []\nbackup:\n  - configs\n  - identity/cred\n",
        )
        .unwrap();
        std::fs::write(sys_dir.join("configs/cred/cred.toml"), "x=1\n").unwrap();
        let root_state = sys_dir.join("identity/cred/signing/issuer-roots.json");
        std::fs::write(&root_state, r#"{"roots":[]}"#).unwrap();
        let root_key = sys_dir.join("identity/cred/signing/roots/root-2.key");
        std::fs::write(
            &root_key,
            "-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----\n",
        )
        .unwrap();

        let _wd = WorkDirWithLock::change(&sys_dir);
        SysCommandHandler::handle_backup(SysBackupArgs {
            debug_log: DebugLogArgs {
                debug: 0,
                log: None,
            },
            output: None,
            keep: 10,
            json: false,
        })
        .await
        .expect("backup");

        // 模拟 identity 丢失，--latest --dry-run 不改现场，再正式恢复。
        std::fs::remove_dir_all(sys_dir.join("identity")).unwrap();
        SysCommandHandler::handle_restore(SysRestoreArgs {
            debug_log: DebugLogArgs {
                debug: 0,
                log: None,
            },
            archive: None,
            latest: true,
            list: false,
            dry_run: true,
        })
        .await
        .expect("dry run restore");
        assert!(!root_state.exists());

        SysCommandHandler::handle_restore(SysRestoreArgs {
            debug_log: DebugLogArgs {
                debug: 0,
                log: None,
            },
            archive: None,
            latest: true,
            list: false,
            dry_run: false,
        })
        .await
        .expect("restore");
        assert!(root_state.exists());
        assert!(
            std::fs::read_to_string(&root_key)
                .expect("restored key")
                .contains("PRIVATE KEY")
        );
    }

    #[test]
    fn test_sys_new_args_getter() {
        once_init_log();
        let args = SysNewArgs {
            name: "test_system".to_string(),
            kind: Some("docker-compose".to_string()),
        };

        assert_eq!(args.debug_level(), 0);
        assert_eq!(args.log_setting(), None);
        assert_eq!(args.name(), "test_system");
        assert_eq!(args.kind(), &Some("docker-compose".to_string()));
    }

    #[test]
    fn test_sys_resolve_args_getter() {
        once_init_log();
        let args = SysResolveArgs {
            debug_log: DebugLogArgs {
                debug: 2,
                log: Some("info".to_string()),
            },
            force: false,
        };

        assert_eq!(args.debug_level(), 2);
        assert_eq!(args.log_setting(), Some("info".to_string()));
        assert!(!args.force);
    }

    #[test]
    fn test_sys_package_args_getter() {
        once_init_log();
        let args = SysPackageArgs {
            debug_log: DebugLogArgs {
                debug: 1,
                log: None,
            },
            force: false,
            output: None,
            full: false,
        };

        assert_eq!(args.debug_level(), 1);
        assert_eq!(args.log_setting(), None);
        assert!(!args.force);
        assert!(args.output.is_none());
        assert!(!args.full);
    }

    #[test]
    fn test_sys_package_full_flag_parses() {
        let cmd = SysCmd::try_parse_from(["gops", "package", "--full"]).unwrap();
        match cmd {
            SysCmd::Package(a) => assert!(a.full),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn test_sys_package_legacy_no_git_alias_parses() {
        // 旧名 `--no-git` 保留为隐藏别名（兼容 2.0.2）
        let cmd = SysCmd::try_parse_from(["gops", "package", "--no-git"]).unwrap();
        match cmd {
            SysCmd::Package(a) => assert!(a.full),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn test_sys_resolve_parses_and_update_alias() {
        // 新名 resolve
        match SysCmd::try_parse_from(["gops", "resolve"]).unwrap() {
            SysCmd::Resolve(_) => {}
            other => panic!("unexpected: {other:?}"),
        }
        // 旧名 update 保留为隐藏别名（兼容 2.3.x）
        match SysCmd::try_parse_from(["gops", "update"]).unwrap() {
            SysCmd::Resolve(_) => {}
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn test_sys_resolve_force_flag_parses() {
        match SysCmd::try_parse_from(["gops", "resolve", "--force"]).unwrap() {
            SysCmd::Resolve(a) => assert!(a.force),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn test_sys_setting_removed() {
        // `sys setting` 已移除（与 `sys new` 重叠）
        assert!(SysCmd::try_parse_from(["gops", "setting"]).is_err());
    }

    #[test]
    fn test_sys_check_removed() {
        // `sys check` 已移除（漂移检查并入 `sys localize` 结尾的 [WARN]）
        assert!(SysCmd::try_parse_from(["gops", "check"]).is_err());
    }

    #[test]
    fn test_sys_localize_args_getter() {
        once_init_log();
        let args = SysLocalizeArgs {
            debug_log: DebugLogArgs {
                debug: 1,
                log: Some("debug".to_string()),
            },
            module: None,
            only: false,
            no_flow: false,
            no_perms_check: false,
        };

        assert_eq!(args.debug_level(), 1);
        assert_eq!(args.log_setting(), Some("debug".to_string()));
        assert!(!args.only);
    }

    #[test]
    fn test_parse_no_flow_flag() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            args: SysLocalizeArgs,
        }
        let cli = Cli::try_parse_from(["x", "--no-flow"]).unwrap();
        assert!(cli.args.no_flow);
        let cli = Cli::try_parse_from(["x"]).unwrap();
        assert!(!cli.args.no_flow);
    }

    #[test]
    fn test_gx_flow_probe() {
        // `true`：`-V` 与 `--exists` 都成功 → 流程存在
        assert!(matches!(
            gx_dispatch::probe_flow("true", "localize", std::path::Path::new(".")),
            FlowProbe::Exists
        ));
        // 有 gx（`-V` 成功）但没有这个流程 → Absent
        let tmp = tempdir().unwrap();
        let gx = fake_gx(
            tmp.path(),
            "#!/bin/sh\nif [ \"$1\" = \"-V\" ]; then exit 0; fi\nexit 1\n",
        );
        assert!(matches!(
            gx_dispatch::probe_flow(&gx, "localize", std::path::Path::new(".")),
            FlowProbe::Absent(_)
        ));
        // gx 本身跑不起来（`-V` 就失败）→ Unavailable，不能当成“没有流程”
        assert!(matches!(
            gx_dispatch::probe_flow("false", "localize", std::path::Path::new(".")),
            FlowProbe::Unavailable(_)
        ));
        assert!(matches!(
            gx_dispatch::probe_flow("/nonexistent/gx-xyz", "localize", std::path::Path::new(".")),
            FlowProbe::Unavailable(_)
        ));
    }

    #[tokio::test]
    async fn test_run_stage_flow_gates_on_kind() {
        // 非 docker-compose 是 no-op：即使 gx 路径不存在也不报错
        SysCommandHandler::run_stage_flow(
            SysKind::Gxl,
            "/nonexistent/gx",
            "localize",
            0,
            &[],
            std::path::Path::new("."),
            true,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn test_run_stage_flow_skips_when_flow_absent() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("ran.txt");
        let pairs = vec![("OUT".to_string(), out.display().to_string())];
        // gx 能用但项目没有 localize 流程 → 跳过，不执行
        let gx = fake_gx(
            dir.path(),
            "#!/bin/sh\nif [ \"$1\" = \"-V\" ]; then exit 0; fi\nexit 1\n",
        );
        SysCommandHandler::run_stage_flow(
            SysKind::DockerCompose,
            &gx,
            "localize",
            0,
            &pairs,
            dir.path(),
            true,
        )
        .await
        .unwrap();
        assert!(!out.exists(), "absent flow must be skipped");
    }

    #[tokio::test]
    async fn test_run_stage_flow_runs_and_injects_env() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let gx = dir.path().join("fake-gx");
        std::fs::write(
            &gx,
            r#"#!/bin/sh
case " $* " in
  *" --exists "*) exit 0 ;;
esac
printf '%s' "$DOMAIN" > "$OUT"
exit 0
"#,
        )
        .unwrap();
        std::fs::set_permissions(&gx, std::fs::Permissions::from_mode(0o755)).unwrap();

        let out = dir.path().join("ran.txt");
        let pairs = vec![
            ("DOMAIN".to_string(), "example.com".to_string()),
            ("OUT".to_string(), out.display().to_string()),
        ];
        SysCommandHandler::run_stage_flow(
            SysKind::DockerCompose,
            gx.to_str().unwrap(),
            "localize",
            0,
            &pairs,
            dir.path(),
            false,
        )
        .await
        .unwrap();

        // 流程被执行，且合并后的配置（DOMAIN）作为环境变量注入子进程
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "example.com");
    }

    #[test]
    fn test_parse_kind() {
        assert_eq!(parse_kind("gxl"), SysKind::Gxl);
        assert_eq!(parse_kind("docker-compose"), SysKind::DockerCompose);
        assert_eq!(parse_kind("compose"), SysKind::DockerCompose);
        assert_eq!(parse_kind("unknown"), SysKind::Gxl);
        assert_eq!(parse_kind(""), SysKind::Gxl);
    }

    #[test]
    fn test_ia_kind_test_mode_defaults_to_gxl() {
        unsafe {
            std::env::set_var("TEST_MODE", "true");
        }
        let kind = SysCommandHandler::ia_kind().unwrap();
        assert_eq!(kind, SysKind::Gxl);
    }

    #[tokio::test]
    async fn test_sys_new_writes_kind() {
        once_init_log();
        let temp_dir = tempdir().unwrap();
        let _wd = WorkDirWithLock::change(temp_dir.path());
        unsafe {
            std::env::set_var("TEST_MODE", "true");
        }

        let args = SysNewArgs {
            name: "compose_demo".to_string(),
            kind: Some("docker-compose".to_string()),
        };
        SysCommandHandler::handle_new(args).await.unwrap();

        let prj = temp_dir.path().join("compose_demo");
        assert_eq!(SysOperator::load_kind(&prj), SysKind::DockerCompose);
        let define = std::fs::read_to_string(prj.join("sys/sys_model.yml")).unwrap();
        assert!(define.contains("kind: docker-compose"));
    }

    #[tokio::test]
    async fn test_sys_new_existing_dir_preserves_files() {
        once_init_log();
        let temp_dir = tempdir().unwrap();
        let _wd = WorkDirWithLock::change(temp_dir.path());
        unsafe {
            std::env::set_var("TEST_MODE", "true");
        }

        // 预先创建同名目录，并放一个用户已有的 docker-compose.yml，模拟“已存在”的场景
        let prj = temp_dir.path().join("gateway");
        std::fs::create_dir_all(&prj).unwrap();
        let existing_compose = "services:\n  app:\n    image: nginx\n";
        std::fs::write(prj.join("docker-compose.yml"), existing_compose).unwrap();

        let args = SysNewArgs {
            name: "gateway".to_string(),
            kind: Some("docker-compose".to_string()),
        };
        SysCommandHandler::handle_new(args).await.unwrap();

        // 不覆盖用户已有的 docker-compose.yml
        let compose = std::fs::read_to_string(prj.join("docker-compose.yml")).unwrap();
        assert_eq!(compose, existing_compose);
        // 旧布局已存在 compose 时，不再额外生成 sys/ 下的新位置
        assert!(!prj.join("sys/docker-compose.yaml").exists());
        // 补齐缺失的骨架文件
        assert_eq!(SysOperator::load_kind(&prj), SysKind::DockerCompose);
        assert!(prj.join("sys-prj.yml").exists());
        assert!(prj.join("sys/sys_model.yml").exists());
        assert!(prj.join("sys/setting/vars.yml").exists());
    }

    #[test]
    fn test_load_sec_dict_normalizes_keys() {
        let temp_dir = tempdir().unwrap();
        let _wd = WorkDirWithLock::change(temp_dir.path()).unwrap();
        let dot_dir = temp_dir.path().join(".galaxy");
        std::fs::create_dir_all(&dot_dir).unwrap();
        std::fs::write(
            dot_dir.join("sec_value.yml"),
            "db_password: secretpw\npostgres_password: secretpgpw\n",
        )
        .unwrap();

        // orion-sec 归一化为大写并加 SEC_ 前缀；掩码/明文转换见 run_cmd 的 sec_env_pairs_for
        let dict = orion_sec::load_sec_dict().unwrap();
        assert!(dict.get("SEC_DB_PASSWORD").is_some());
        assert!(dict.get("SEC_POSTGRES_PASSWORD").is_some());
    }

    #[tokio::test]
    async fn test_sys_localize_resolves_vars_when_unresolved() {
        once_init_log();
        let temp_dir = tempdir().unwrap();

        // 先在 temp_dir 下创建一个 docker-compose 系统
        {
            let _wd = WorkDirWithLock::change(temp_dir.path()).unwrap();
            let new_args = SysNewArgs {
                name: "compose_demo".to_string(),
                kind: Some("docker-compose".to_string()),
            };
            SysCommandHandler::handle_new(new_args).await.unwrap();
        }

        // 进入系统目录，默认 localize：应自动 update 并生成 .env
        {
            let _wd = WorkDirWithLock::change(temp_dir.path().join("compose_demo")).unwrap();
            let localize_args = SysLocalizeArgs {
                debug_log: DebugLogArgs {
                    debug: 0,
                    log: None,
                },
                module: None,
                only: false,
                no_flow: false,
                no_perms_check: false,
            };
            SysCommandHandler::handle_localize(localize_args)
                .await
                .unwrap();
        }

        let env = std::fs::read_to_string(temp_dir.path().join("compose_demo/.env")).unwrap();
        assert!(
            env.contains("SERVICE_IMAGE=nginx:alpine"),
            "unexpected .env: {env}"
        );
        assert!(env.contains("REPLICAS=1"), "unexpected .env: {env}");

        // 值文件是注释模板：存在但默认不生效（不钉住系统默认值）
        let value_file = temp_dir.path().join("compose_demo/values/sys_value.yml");
        let text = std::fs::read_to_string(&value_file).unwrap();
        assert!(
            text.lines()
                .all(|l| l.trim().is_empty() || l.trim().starts_with('#')),
            "template should be fully commented: {text}"
        );
        assert!(
            text.contains("# REPLICAS: 1"),
            "template missing vars: {text}"
        );
    }

    #[tokio::test]
    async fn test_sys_localize_merges_partial_ops_project_values() {
        once_init_log();
        let temp_dir = tempdir().unwrap();
        let prj = temp_dir.path().join("proj");
        std::fs::create_dir_all(&prj).unwrap();

        // 1. 项目下创建 docker-compose 系统
        {
            let _wd = WorkDirWithLock::change(&prj).unwrap();
            SysCommandHandler::handle_new(SysNewArgs {
                name: "my-sys".to_string(),
                kind: Some("docker-compose".to_string()),
            })
            .await
            .unwrap();
        }

        // 2. 项目声明该系统
        std::fs::write(
            prj.join("ops-prj.yml"),
            "name: proj\nwork_envs:\n  dep_root: ''\n  deps: []\nsys_models:\n- sys:\n    name: my-sys\n    kind: docker-compose\n    vender: ''\n  addr:\n    url: http://example.com/my-sys.tar.gz\n",
        )
        .unwrap();

        // 3. 解析变量（生成 sys/merged_vars.yml，并初始化项目值文件）
        {
            let _wd = WorkDirWithLock::change(prj.join("my-sys")).unwrap();
            SysCommandHandler::handle_resolve(SysResolveArgs {
                debug_log: DebugLogArgs {
                    debug: 0,
                    log: None,
                },
                force: false,
            })
            .await
            .unwrap();
        }

        // 4. 项目值文件只写需要修改的项（部分覆盖）
        let prj_values = prj.join("values/my-sys");
        std::fs::write(prj_values.join("sys_value.yml"), "SERVICE_PORT: 9090\n").unwrap();

        // 5. 在系统目录内 localize：未列出的项取系统默认值
        {
            let _wd = WorkDirWithLock::change(prj.join("my-sys")).unwrap();
            SysCommandHandler::handle_localize(SysLocalizeArgs {
                debug_log: DebugLogArgs {
                    debug: 0,
                    log: None,
                },
                module: None,
                only: false,
                no_flow: false,
                no_perms_check: false,
            })
            .await
            .unwrap();
        }

        let env = std::fs::read_to_string(prj.join("my-sys/.env")).unwrap();
        assert!(env.contains("SERVICE_PORT=9090"), "unexpected .env: {env}");
        assert!(
            env.contains("SERVICE_IMAGE=nginx:alpine"),
            "unexpected .env: {env}"
        );
        assert!(env.contains("REPLICAS=1"), "unexpected .env: {env}");
    }

    #[tokio::test]
    async fn test_sys_localize_ops_template_only_uses_defaults() {
        once_init_log();
        let temp_dir = tempdir().unwrap();
        let prj = temp_dir.path().join("proj");
        std::fs::create_dir_all(&prj).unwrap();

        // 项目下创建 docker-compose 系统并声明到 ops-prj.yml
        {
            let _wd = WorkDirWithLock::change(&prj).unwrap();
            SysCommandHandler::handle_new(SysNewArgs {
                name: "my-sys".to_string(),
                kind: Some("docker-compose".to_string()),
            })
            .await
            .unwrap();
        }
        std::fs::write(
            prj.join("ops-prj.yml"),
            "name: proj\nwork_envs:\n  dep_root: ''\n  deps: []\nsys_models:\n- sys:\n    name: my-sys\n    kind: docker-compose\n    vender: ''\n  addr:\n    url: http://example.com/my-sys.tar.gz\n",
        )
        .unwrap();

        // 首次 localize：自动解析变量，并在**项目值目录**生成注释模板
        {
            let _wd = WorkDirWithLock::change(prj.join("my-sys")).unwrap();
            SysCommandHandler::handle_localize(SysLocalizeArgs {
                debug_log: DebugLogArgs {
                    debug: 0,
                    log: None,
                },
                module: None,
                only: false,
                no_flow: false,
                no_perms_check: false,
            })
            .await
            .unwrap();
        }

        // 模板落在项目值目录，且全为注释
        let tpl = prj.join("values/my-sys/sys_value.yml");
        let text = std::fs::read_to_string(&tpl).unwrap();
        assert!(
            text.lines()
                .all(|l| l.trim().is_empty() || l.trim().starts_with('#')),
            "template should be fully commented: {text}"
        );

        // 模板未取消注释 -> .env 完全取系统默认值
        let env = std::fs::read_to_string(prj.join("my-sys/.env")).unwrap();
        assert!(
            env.contains("SERVICE_IMAGE=nginx:alpine"),
            "unexpected .env: {env}"
        );
        assert!(env.contains("REPLICAS=1"), "unexpected .env: {env}");
    }

    #[tokio::test]
    async fn test_sys_localize_only_errors_when_vars_unresolved() {
        once_init_log();
        let temp_dir = tempdir().unwrap();

        // 新建 docker-compose 系统（尚未 update，无 merged_vars.yml）
        {
            let _wd = WorkDirWithLock::change(temp_dir.path()).unwrap();
            SysCommandHandler::handle_new(SysNewArgs {
                name: "only_demo".to_string(),
                kind: Some("docker-compose".to_string()),
            })
            .await
            .unwrap();
        }

        // --only 跳过 update：变量未解析时应给出明确错误
        {
            let _wd = WorkDirWithLock::change(temp_dir.path().join("only_demo")).unwrap();
            let result = SysCommandHandler::handle_localize(SysLocalizeArgs {
                debug_log: DebugLogArgs {
                    debug: 0,
                    log: None,
                },
                module: None,
                only: true,
                no_flow: false,
                no_perms_check: false,
            })
            .await;
            assert!(result.is_err(), "--only should fail without resolved vars");
            let err = format!("{:?}", result.unwrap_err());
            assert!(err.contains("系统变量未解析"), "unexpected error: {err}");
        }
    }

    #[tokio::test]
    async fn test_sys_diff_lists_overrides_from_value_file() {
        once_init_log();
        let temp_dir = tempdir().unwrap();

        // 项目下创建 docker-compose 系统并解析变量
        {
            let _wd = WorkDirWithLock::change(temp_dir.path()).unwrap();
            SysCommandHandler::handle_new(SysNewArgs {
                name: "diff_demo".to_string(),
                kind: Some("docker-compose".to_string()),
            })
            .await
            .unwrap();
        }

        let sys_dir = temp_dir.path().join("diff_demo");
        {
            let _wd = WorkDirWithLock::change(&sys_dir).unwrap();
            SysCommandHandler::handle_resolve(SysResolveArgs {
                debug_log: DebugLogArgs {
                    debug: 0,
                    log: None,
                },
                force: false,
            })
            .await
            .unwrap();
        }

        // 客户覆盖层只写需要改的项
        std::fs::write(
            sys_dir.join("values/value.yml"),
            "SERVICE_IMAGE: custom:1\n",
        )
        .unwrap();

        let spec = SysOperator::load(&sys_dir).unwrap();
        let val_path = resolve_sys_value_path(&sys_dir);
        let (initial, effective) = SysCommandHandler::sys_value_layers(&spec, &val_path).unwrap();
        let rows: Vec<_> = report::diff_layers(&initial, &effective)
            .into_iter()
            .filter(|r| r.state() != report::ValueState::Same)
            .collect();

        let row = rows
            .iter()
            .find(|r| r.key() == "SERVICE_IMAGE")
            .expect("SERVICE_IMAGE override row");
        assert_eq!(row.initial(), Some("nginx:alpine"));
        assert_eq!(row.effective(), Some("custom:1"));
        assert_eq!(row.origin(), Some("customer"));
        // 覆盖后仍显示变量声明的可变性（system 允许被站点覆盖；不再错误写成 module）
        assert_eq!(row.mutability(), Some("system"));
        assert_eq!(row.state(), report::ValueState::Changed);

        // 未被覆盖的默认值不出现
        assert!(!rows.iter().any(|r| r.key() == "REPLICAS"));

        // `--all`：同一份层比对保留 same 行；默认模式不含
        let all_rows = SysCommandHandler::value_rows(&initial, &effective, true);
        assert!(all_rows.len() > rows.len());
        assert!(
            all_rows
                .iter()
                .any(|r| r.key() == "REPLICAS" && r.state() == report::ValueState::Same)
        );
        assert_eq!(
            report::value_section_title("[sys]", &all_rows, true),
            format!(
                "[sys] 值总览 ({} 项，其中 {} 项变更):",
                all_rows.len(),
                rows.len()
            )
        );
        assert_eq!(
            report::value_section_title("[sys]", &rows, false),
            format!("[sys] 值变更 ({} 项):", rows.len())
        );

        // handle_diff 端到端可跑通（含 --json 分支）
        {
            let _wd = WorkDirWithLock::change(&sys_dir).unwrap();
            SysCommandHandler::handle_diff(SysDiffArgs {
                debug_log: DebugLogArgs {
                    debug: 0,
                    log: None,
                },
                json: true,
                all: false,
            })
            .await
            .unwrap();
            SysCommandHandler::handle_diff(SysDiffArgs {
                debug_log: DebugLogArgs {
                    debug: 0,
                    log: None,
                },
                json: true,
                all: true,
            })
            .await
            .unwrap();
        }
    }

    #[test]
    fn test_sys_diff_all_flag_parses() {
        match SysCmd::try_parse_from(["gops", "diff"]).unwrap() {
            SysCmd::Diff(a) => assert!(!a.all, "缺省只看变更"),
            _ => panic!("expected diff"),
        }
        for argv in [["gops", "diff", "--all"], ["gops", "diff", "-a"]] {
            match SysCmd::try_parse_from(argv).unwrap() {
                SysCmd::Diff(a) => assert!(a.all),
                _ => panic!("expected diff"),
            }
        }
    }

    #[test]
    fn test_sys_perms_flags_parse() {
        let check = SysCmd::try_parse_from(["gops", "perms"]).unwrap();
        match check {
            SysCmd::Perms(a) => {
                assert!(!a.apply, "缺省是 --check");
                assert!(!a.json);
            }
            _ => panic!("expected perms"),
        }

        let apply = SysCmd::try_parse_from(["gops", "perms", "--apply", "--json"]).unwrap();
        match apply {
            SysCmd::Perms(a) => {
                assert!(a.apply);
                assert!(a.json);
            }
            _ => panic!("expected perms"),
        }

        assert!(
            SysCmd::try_parse_from(["gops", "perms", "--check", "--apply"]).is_err(),
            "--check 与 --apply 互斥"
        );
        assert!(SysCmd::try_parse_from(["gops", "perms", "--check"]).is_ok());

        // `--config-only`：CI 用的“只验证配置”模式；与 --apply 互斥（它不改盘）。
        match SysCmd::try_parse_from(["gops", "perms", "--config-only"]).unwrap() {
            SysCmd::Perms(a) => {
                assert!(a.config_only);
                assert!(!a.apply);
            }
            _ => panic!("expected perms"),
        }
        assert!(
            SysCmd::try_parse_from(["gops", "perms", "--config-only", "--apply"]).is_err(),
            "--config-only 与 --apply 互斥"
        );
    }

    #[test]
    fn test_sys_localize_no_perms_check_flag_parses() {
        let cmd = SysCmd::try_parse_from(["gops", "localize", "--no-perms-check"]).unwrap();
        match cmd {
            SysCmd::Localize(a) => assert!(a.no_perms_check),
            _ => panic!("expected localize"),
        }
    }

    fn fake_gx(dir: &Path, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("gx");
        std::fs::write(&path, body).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// gx 根本跑不起来（这里模拟 HOME 拼接错 / 版本不可用）：升级事务必须当场失败。
    #[tokio::test]
    async fn strict_stage_flow_fails_when_gx_cannot_run() {
        let tmp = tempdir().unwrap();
        let gx = fake_gx(tmp.path(), "#!/bin/sh\nexit 1\n");
        let err = SysCommandHandler::run_stage_flow(
            SysKind::DockerCompose,
            &gx,
            "localize",
            0,
            &[],
            tmp.path(),
            true,
        )
        .await
        .expect_err("strict 必须报错");
        assert!(err.to_string().contains("未执行"), "{err}");
    }

    /// gx 可用、只是项目没有这个流程：strict 也必须放过（compose 常态）。
    #[tokio::test]
    async fn strict_stage_flow_allows_project_without_flow() {
        let tmp = tempdir().unwrap();
        let gx = fake_gx(
            tmp.path(),
            "#!/bin/sh\nif [ \"$1\" = \"-V\" ]; then exit 0; fi\nexit 1\n",
        );
        SysCommandHandler::run_stage_flow(
            SysKind::DockerCompose,
            &gx,
            "localize",
            0,
            &[],
            tmp.path(),
            true,
        )
        .await
        .expect("没有流程是正常情况");
    }

    /// 交互式 `sys localize` 保持宽容（只告警），不改变旧行为。
    #[tokio::test]
    async fn non_strict_stage_flow_only_warns_when_gx_cannot_run() {
        let tmp = tempdir().unwrap();
        let gx = fake_gx(tmp.path(), "#!/bin/sh\nexit 1\n");
        SysCommandHandler::run_stage_flow(
            SysKind::DockerCompose,
            &gx,
            "localize",
            0,
            &[],
            tmp.path(),
            false,
        )
        .await
        .expect("交互式 localize 不因 gx 缺失而失败");
    }
}
