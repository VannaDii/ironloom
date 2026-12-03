# 部署

打包的 Helm chart 包含固定版本的 PostgreSQL 18 和 OpenFGA 服务。Ironloom 与 OpenFGA 使用独立的数据库和应用角色；数据库、服务状态、项目和模型使用独立持久卷。选择外部数据库时，设置 `postgresql.enabled=false` 以及 `database.existingSecret` / `database.urlKey`。选择外部 OpenFGA 时，设置 `openfga.enabled=false`、明确的 `openfga.url` 和可选服务令牌 secret。连接失败不会改用另一安装。原生主机上的托管依赖启动仍未完成。

新的 Helm 安装通过 `initialization.enabled=true` 创建一次性初始化任务。Ironloom 拒绝已有 schema；OpenFGA 初始化器在运行其官方 schema 初始化命令前要求应用数据库为空。升级和 pod 重启不会运行这些任务。对于已初始化的安装，设置 `initialization.enabled=false` 并重新打开原有持久数据。不得通过删除数据或持久卷使初始化成功。首次引导保留原来唯一已认证管理员。

```mermaid
flowchart LR
  DB[(Fresh PostgreSQL)] --> Init[ironloom initialize]
  Init --> Service[ironloom serve]
  FGA[Configured OpenFGA] --> Service
  Service --> Account[Register and authenticate]
  Account --> Bootstrap[One-time bootstrap]
  Bootstrap --> Ready[Recover same-user initial grants]
```

镜像构建固定版本的 Flutter 网页客户端，并从 `/usr/share/ironloom/operator` 提供文件。`runtime.operatorAssetsRoot` 设置 `IRONLOOM_OPERATOR_ASSETS_ROOT`；省略该环境变量即可仅提供 API。配置的绝对目录和索引必须已存在且可读；启动不会创建它们。导航遵循 `runtime.publicUrl` 及部署前缀，支持根路径末尾有无斜杠两种形式。GET/HEAD 支持 MIME 类型和字节范围且不缓存；缺失文件和未知 API 路径返回 404。SPA 导航返回索引。规范路径包含检查拒绝目录穿越和符号链接逃逸。服务无需 root、额外能力或可写根文件系统；这不代表命令命名空间、GPU、Mac 或真实原生 relay 注册已通过验证。

通过现有配置 Secret 提供 `IRONLOOM_CONFIG_KEY`，值为 base64 编码的 32 字节密钥。安装令牌在首次认证引导时消耗，不是可重复使用的管理员密码。普通账户通过认证注册路由创建。配置包含部署基础路径的 `runtime.publicUrl`，以及明确的正数 `download.maxFileBytes` / `download.maxTransferBytes`。

渲染 Chart 不会部署服务或验证推理。项目、模型和数据库的持久化根目录及所有者保持独立。不要通过删除 PVC 或重置安装来绕过连接或认证失败。


服务现在在公开部署路径下提供配置、指令、会话状态、历史和可重放 SSE。SSE 要求 `Last-Event-ID`；缓冲区溢出时发送 `ironloom.error` 并要求重新同步。断开连接或关闭传输不会取消执行。请配置稳定的 `IRONLOOM_NODE_ID` 和独立的绝对路径 `IRONLOOM_PROJECTS_ROOT` / `IRONLOOM_MODELS_ROOT`；Helm 提供独立持久卷。适配器、沙箱和完整执行仍在开发中。


Linux 命令隔离使用独立辅助进程、bubblewrap 命名空间、通过文件描述符固定的写入路径和 seccomp。隔离失败时绝不执行命令。原生 Linux 功能测试覆盖文件系统隔离、符号链接拒绝和后代进程清理。容器包含 bubblewrap/Git，使用 UID/GID 1000。完整工作流、Alpine 执行验证及 Mac/GPU 工作仍未完成。


调度租约绑定所属节点、确切服务实例和单调递增的所有权令牌。租约过期不会自动续租或重试；未停止的进程和未确认的外部变更会阻止显式恢复。沙箱辅助进程从启动阶段保护父进程终止。原生测试通过，但此主机默认 Docker 策略禁止创建命名空间，因此容器工作进程拒绝执行，尚未获得验证。完整调度工作流仍在开发中。

Linux 文件权限区分精确文件 `write_files` 与目录子树 `write_directories`。精确文件的创建、编辑、删除和移动通过原生文件工具完成；命令仅获得明确授权的目录挂载。可写目录拒绝硬链接，seccomp 禁止创建新硬链接。持久化路径所有权会保留至确认终止或完成协调，即使租约已经过期。完整运行时网关集成仍在进行。

Linux 命令准入要求外部监督和仅限自身的可写委派 cgroup v2 子树。原生 systemd 示例位于 `deploy/systemd/ironloom.service`；同时设置字面单位名 `IRONLOOM_COMMAND_SYSTEMD_UNIT` 和绝对路径 `IRONLOOM_COMMAND_CGROUP_ROOT`。验证生产执行器前，必须核对真实单位、MainPID、cgroup 成员关系、委派、整个单位停止、强制终止及有限停止策略。监督缺失或不匹配时命令不可用，但管理和配置仍可用。可写路径或空 cgroup 探测本身不是所有者死亡清理验证。单位停止涵盖 Ironloom 及其命令子组，不涵盖单独管理的 PostgreSQL/OpenFGA；普通命令取消仅针对自己的子组。

默认 Docker/Helm 安全设置不提供可写 cgroup 委派，也未验证该生命周期。容器路线仍需要明确支持的 init/runtime 所有者死亡契约及仅属于自身的委派可写子树；不要使用特权容器、`CAP_SYS_ADMIN` 或全主机可写 cgroup 挂载。Docker Desktop 的 Linux VM 属于该部署边界。生产 Alpine 目标保持不变；开发和全工作区验证使用 Debian/GNU。
