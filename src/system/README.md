# system 模块说明

`src/system/` 对应 `gops sys` 这一组能力。

## 目标

系统层负责把多个模块组织成一个可操作、可本地化、可交付的系统对象。

它解决的是：

- 系统骨架如何初始化
- 系统模型如何维护
- 模块列表如何维护
- 系统设置如何初始化
- 系统级下载、安装、启动、停止、状态、诊断如何组织

## 当前目录

```text
src/system/
├── conf.rs
├── init.rs
├── mod_list.rs
├── operator.rs
├── path.rs
├── refs.rs
├── spec.rs
├── setting/
│   ├── export.rs
│   ├── localize.rs
│   ├── mod.rs
│   ├── sys.rs
│   └── templatize.rs
└── README.md
```

## 主要文件

### `operator.rs`

系统对象入口。`gops sys new`、`update`、`localize` 以及各类系统操作命令都会落到这里。

### `conf.rs`

系统配置对象 `SysConf`（序列化到 `sys-prj.yml`），目前只含 `test_envs` 依赖集。部署类型 `SysKind`（`gxl` / `docker-compose`）也定义在这里。

### `spec.rs`

系统定义（`SysDefine`，序列化到 `sys/sys_model.yml`）与初始化模板。`SysDefine` 含 `name` / `model`（可选，纯 compose 无型号）/ `kind` / `vender`；`kind` 决定 `sys` 命令分派到 gx 还是 docker compose。

### `mod_list.rs`

系统模块列表相关逻辑。`sys/mod_list.yml` 为**可选**：缺失时按空模块列表处理（例如纯 docker-compose 系统，不组合 galaxy-ops 模块）。

### `path.rs`

系统路径组织，负责定位：

- `sys-prj.yml`
- `sys/sys_model.yml`
- `sys/mod_list.yml`（可选）
- `sys/setting/...`

### `setting/`

系统设置、本地化和模板化相关逻辑。

## 与 CLI 的对应

```text
# gops sys —— 定义 / 交付 / 工件
gops sys new [--kind gxl|docker-compose]
gops sys resolve
gops sys package
gops sys localize
gops sys diff

# gops run —— 运行时运维
gops run download/install/uninstall/start/stop/status/diagnose
```

`gops run download/install/uninstall/start/stop/status/diagnose` 按 `sys/sys_model.yml` 的 `kind` 分派：

- `gxl`（默认）：委托给外部 `gx`（`$HOME/bin/gx`，即 `gx run <cmd>`）。
- `docker-compose`：映射到 `docker compose`（`download`→`pull`、`install`→`create`、`start`→`up -d`、`stop`→`stop`、`uninstall`→`down`、`status`→`ps`、`config`→`config`）。

`gops run diagnose` **不再**是 `docker compose config`（那是 `gops run config`），而是**运行时体检**：

1. 采集事实：`compose config --format json` + `ps` + `inspect` + 宿主 `stat` + 容器日志尾部；
2. 内置检查（通用）：容器状态/健康/重启/OOM、挂载源存在性、端口重复发布、私钥权限、日志错误线索；
3. 调系统自己的 `diagnose` 流程（`sys/workflows/operators.gxl`）拿**业务结论**；
4. 归并 → 人读（`[OK]/[WARN]/[FAIL]`，TTY 着色）或 `--json`，退出码 `0/1/2`。

日志检查（`gops.logs.<svc>`）做了三件事：**脱敏**（`password/token/bearer` 的值换成 `***`）、
**去噪**（否定式/统计行不计，`--log-ignore <子串>` 可重复屏蔽）、**折叠**（同一条错误 `×N`）。

契约（上下文与结果两份 JSON、`GOPS_DIAGNOSE_*` 环境变量）见
[`docs/design/run-diagnose.md`](../../docs/design/run-diagnose.md)。

## 值变更表（`sys diff` / `localize` 末尾）

`diff` 回答的是“**哪些值被覆盖、被哪一层覆盖**”：

```text
gops sys diff [--json]
```

比对「初始层」（`merged_vars.yml` 的 `immutable:` + `system:` 两段，`origin=sys-defaults`）与「生效层」（⊕ `values/sys_value.yml`(`sys-setting`) ⊕ `values/value.yml`(`customer`)，均为**未展开**值，避免 `${VAR}` 带来伪变更），逐键列出：

| 列 | 含义 |
|---|---|
| `KEY` | 变量名 |
| `INITIAL` | 初始层取值（`-` 表示初始层无此键） |
| `EFFECTIVE` | 生效值 |
| `ORIGIN` | 生效值来自哪一层（`sys-defaults` / `sys-setting` / `customer`） |
| `MUTABILITY` | 变量声明的可变性（`immutable` / `system` / `module`；覆盖层沿用初始层声明） |
| `STATE` | `same` / `changed` / `added` / `removed`（表格只列非 `same` 行） |

`localize` 结束时也会打印同一张表（无覆盖时打 `[OK] 值无覆盖`）。`gops mod diff` 同理，但按模型分组，初始层为 `mod/<model>/vars.yml`（`mod-default`），来源另有 `mod-setting`（`mod_value.yml`）与 `global`。

### 不可覆盖变量（`immutable:` / `locked_values`）

栈可以声明由栈版本托管、站点 `values` 不得覆盖的变量，两种写法等价：

- `sys/setting/vars.yml` 的 `immutable:` 段（变量定义本身不可变）：

  ```yaml
  immutable:
    - name: GATEWAY_TAG
      value: v0.86.0-alpha
  ```

- `sys-prj.yml` 的 `locked_values:`（锁定已在 `system:` 段声明的变量）：

  ```yaml
  locked_values:
    - GATEWAY_TAG
  ```

`immutable:` 变量会保留在 `sys/merged_vars.yml` 中并进入 localize 基线（导出到 `.env`）；
站点 `values/sys_value.yml` / `values/value.yml` 若写入与栈值不同的不可覆盖变量，
`gops sys localize` 会在写 `.env` 之前**阻断（非零退出）**并指出变量名与来源文件。
`values/sys_value.yml` 的注释模板只列可覆盖的 `system:` 变量。

### 模块分组（gxl 系统）

对 gxl 系统（有 `sys/mod_list.yml`），`sys localize` 会逐模块消费 `values/<mod>/mod_value.yml`，因此 `sys diff` / `localize` 也会**按模块分组**呈现（与 `ModuleSpecRef::sys_localize` 一致）：

```text
[sys] 值变更 (1 项):
KEY        INITIAL      EFFECTIVE    ORIGIN    MUTABILITY  STATE
------------------------------------------------------------------
NGINX_TAG  1.25-alpine  1.27-alpine  customer  system      changed
[mod: warp-parse] 值变更 (1 项):
KEY  INITIAL  EFFECTIVE  ORIGIN       MUTABILITY  STATE
---------------------------------------------------------
CPU  1000     2000       mod-setting  module      changed
```

- 初始层 = 模块默认值（`sys/<model>/mods/<mod>/vars.yml`）；生效层 = 默认值 ⊕ `values/<mod>/value.yml`(`mod-cust`) ⊕ `values/<mod>/mod_value.yml`(`mod-setting`) ⊕ 系统层。
- 模块内容未下载（`sys/<model>/mods/<mod>` 缺失）时打 `[WARN]` 并跳过——先 `gops sys resolve`。
- 值文件键**大小写不敏感**（加载时归一化为大写）；`sys diff --json` 为 `{ "system": [...], "modules": [{ "module": …, "changes": [...] }] }`，只含有变更的分组。

### 文件覆盖层（`sys diff`）

`sys diff` 还会列出**文件级的覆盖**：`sys/setting/<mod>/**` 相对模块 `<mod>/spec/**` 的**新增 / 替换**（localize 会把 setting 层与模块 `spec/` 都渲染进 `local/`，所以这就是「setting 覆盖了模块默认的哪些文件」）：

```text
文件变更 (6 项) @ sys/arm-mac14-host/mods/warp-fusion/local ← sys/setting/warp-fusion:
FILE                                          STATE
------------------------------------------------------
models/rules/01-stats/nginx_ip_stats.wfl      created
models/schemas/nginx.wfs                      created
models/schemas/windows.toml                   replaced
topology/sinks/business.d/nginx.toml          created
```

- 纯**路径 + 内容（sha256）**比对：不需要渲染，也不依赖上一次 localize 的磁盘状态（区别于 `localize` 末尾的表，后者报的是“本次磁盘变动”）。
- `--json` 的 `files` 字段：`[{ "target": "<输出 ← 源>", "changes": [{ "path", "state" }] }]`。

## 文件变更表（`localize` 末尾）

`localize` 除写值与 `.env` 外，还会**渲染文件**（sys setting 模板 `src` → `dst`；mod 为 `spec/` → `local/`）。落地后打印本次**新增 / 替换**的文件表：

```text
文件变更 (2 项) @ sys/arm-mac14-host/mods/warp-fusion/local ← sys/setting/warp-fusion:
FILE          STATE
----------------------
artifact.yml  created
depends.yml   replaced
```

标头是 `<输出目录> ← <源模板>`：一次 localize 有多个渲染目标（模块 `spec/`、`sys/setting/<mod>`）会写入**同一个** `local/`，这样能看出每张表的来源。

- 用 localize **前后内容指纹（sha256）比对**：清空输出树再重建不会把内容未变的文件误报为变更。
- 只报 `created` / `replaced`；**删除不报**（重建输出树时属常态）。
- 只列**变更**文件；未变的 setting 文件不出现在表里（同 `git diff` 语义）。
- 需前后基线，故只在 `localize` 呈现；`diff` 仍只呈现值。

## 可选阶段流程（`localize` 扩展点）

`kind: docker-compose` 的系统在 `gops sys localize` 写完 `.env` 之后，**若项目定义了同名 gx 流程 `localize` 则执行它**（`gx run localize`）；否则跳过。这样 compose 系统也有了「本地化后自定义动作」的扩展点（渲染配置模板、生成证书/密钥等），与 `gxl` 系统的扩展点统一。

- **声明只有一处**：流程写在 `_gal/work.gxl`，不在 `sys_model.yml` 里再声明。
- **判定确定**：用 `gx run --exists localize`（galaxy-flow ≥ 0.14）判定存在性，不靠试跑猜退出码。
  gx < 0.14 不认识 `--exists`（clap 退 2，`unexpected argument`）——这**不是**「没有这个流程」，
  否则所有阶段流程都会被静默跳过（报成功、配置却没渲染）。这类情况归到「gx 不可用」，按下面的口径报出来。
- **执行命令**：`gx run -e default -d <debug> localize`——因此流程需能用 `env default` 运行（conf 里声明 `env default`；脚手架生成的 `_gal/work.gxl` 已包含）。
- **跳过与告警**：项目**没有**该流程 → 跳过（compose 系统照常可用；`-d 1` 打印跳过原因）；
  gx **不可用**（未安装 / 版本过旧 / 跑不起来）→ 交互式 `sys localize` 打**一行 WARN**（不再静默），
  `prj upgrade` 的事务（strict）直接失败。确实不需要流程时用 `--no-flow`。
- **顺序**：gops 先写完 `.env`，再跑流程。
- **值传递**：合并后的配置（与 `.env` **完全一致**——同一批键、同样做过 `${}` 展开）会作为**环境变量注入** gx 子进程，流程里可直接读 `${DOMAIN}` 等；注入时会**保留** `PATH`/`HOME`/`SHELL`/`LD_*`/`DYLD_*`/`GX*`/`GXL_*` 等关键变量不被覆盖（避免破坏 gx 自身或其 shell）。
- **失败即失败**：流程非零退出 → `sys localize` 整体失败。
- **跳过开关**：`gops sys localize --no-flow`。

> 机制与阶段名无关（当前只接 `localize`、且只对 `docker-compose` 生效）；后续要对 `install`/`start`/… 或 `gxl` 放开，只需在 `SysCommandHandler::run_stage_flow` 的调用点接入。

## 密钥处理

密钥**不落盘到配置、不进 `.env`**，用 `${SEC_xxx}` 占位 + 运行时注入：

```text
```yaml
sys-prj.yml: secrets.file  →  .wist/sec-value.yml（系统根内的相对路径；只指路，不含值）
sys/docker-compose.yaml    →  ${SEC_DB_PASSWORD}（原生占位）
sys localize               →  .env = 系统默认值 + values 覆盖（仅非密钥）
sys start (compose)        →  system::sec::load_for_system() → secrets.expose.run → 注入子进程环境
```

### 注入范围（`secrets.expose`）

默认：`run` / `sec` = 全量，`localize` = **不注入**（新入口必须显式开）。

```yaml
secrets:
  file: .wist/sec-value.yml
  expose:
    run: all                      # 或缺省
    localize:                     # 缺省 none
      - SEC_CENTER_*
      - SEC_STATION_WEB_PASSWORD
    sec:
      - SEC_CENTER_*
```

- 模式只支持 `*`（可匹配空串），匹配对象是**归一化后的变量名**（`SEC_...`），大小写不敏感；
- 消费方名拼错（`loclize`）会在解析清单时报错；
- 一条模式都没命中 → 警告（键名漂移的哨兵），不阻断；
- `[]` = 显式不注入；
- 只影响**注入**，`gops sec list` / `get` 仍看全量；`gops sec list --for <消费方>` 可预览。

- **变量名自动派生**：`orion-sec` 归一化为「大写 + `SEC_` 前缀」（`db_password` → `SEC_DB_PASSWORD`，
  已带前缀不重复加），所以清单里**不写变量名**，与 `sys/configs/**.tpl` 的 `${SEC_*}` 占位天然对齐。
- **加载入口唯一**：`galaxy_ops::system::sec::load_for_system()`；`gops run` 与 `gops sec` 共用。
- **未声明时**才回退 `<系统根>/.galaxy/sec_value.yml` → `./.galaxy/sec_value.yml` → `~/.galaxy/sec_value.yml`
  （旧约定），文件缺失返回空集。
- **声明了就硬失败**：清单写了 `secrets.file` 但文件不存在 → 直接报错，**不会**静默回退到其它文件
  （静默回退会把 A 栈的密钥注入 B 栈）。
- **安全校验（全部 fail-closed）**：
  - 路径必须是系统根内的**相对路径**，不允许 `.` / `..` / 绝对路径 / 符号链接，canonicalize 后仍在根内；
  - 权限必须只对属主可读（`0600` / `0400` 等），属主须与进程 euid 一致（root 运行时跳过属主判断）；
  - 只接受**标量字符串**：`123456`（数字）、`0123`（丢前导零）、`1e5`（浮点）、嵌套结构一律拒绝，
    请在密钥文件里加引号；
  - 键名归一化后必须是**合法环境变量名**（`[A-Za-z_][A-Za-z0-9_]*`）——`db.password` 这类键会让
    子进程拿到无效变量，直接拒绝；
  - 解析错误**只保留位置信息**，不带出值。
- 密钥只存在于 `docker compose` / `gops sec run` 那个子进程的环境里，进程结束即消失；不进 argv
  （`ps` 不可见）。
- `gops run config`（`docker compose config`）与 `gops run diagnose` 注入**掩码值 `********`**，避免泄露。
- `gops sec get` 默认输出掩码，`--show` 才明文；**没有** `sec env` 子命令——生成 `export ...` 供 `eval`
  会成为命令注入面，并让密钥长期留在交互 shell 的环境里。

## 输出对象

当前系统层最终管理的是这种对象结构：

```text
<system-root>/
├── sys-prj.yml             # 系统配置（test_envs 依赖集）
├── version.txt
├── _gal/
├── values/                 # 值文件目录（sys_value.yml 为注释模板：取消注释要覆盖的项即可；localize 后生成 .env，仅非密钥配置）
└── sys/
    ├── sys_model.yml       # 系统定义（name / model 可选 / kind / vender；kind 决定命令分派）
    ├── docker-compose.yaml # 纯 docker-compose 系统的 compose 定义（sys new 默认生成，用 ${VAR} 占位）
    ├── mod_list.yml        # 可选，缺失时视为空模块列表
    ├── merged_vars.yml    # 聚合变量（sys resolve 生成：模块变量 ⊕ immutable/system 系统变量，需入库）
    ├── setting/
    │   ├── vars.yml        # immutable / system 变量定义（源，版本化）
    │   └── list.yml        # 可选，按模块的本地化列表；纯 docker-compose 系统可省略
    └── workflows/          # 可选，GXL 运维流；纯 docker-compose 系统可省略
```

compose 属于「系统定义」，默认随 `sys/` 一起内收。`gops sys` 按
`sys/{compose,docker-compose}.{yaml,yml}` → `<root>/{compose,docker-compose}.{yaml,yml}`
查找（`sys/` 优先，`compose.*` 与 docker 自身的发现优先级一致）。**无论文件放在哪，
项目目录都锚定在系统根**：项目名 = 系统根目录名，相对挂载与 `.env` 都相对系统根，
所以 compose 里的相对挂载写法不需要改。旧布局（compose 放在系统根）不改动也能继续跑。

## 关系

系统是模块之上的组合层，也是运维项目导入的来源对象：

```text
module -> system -> ops_prj
```
