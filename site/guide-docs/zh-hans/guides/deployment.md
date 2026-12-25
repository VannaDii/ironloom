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

Linux 服务和工作进程部署在容器中，包括 k3s；不要求原生 Linux 节点。原生 macOS 支持多个本地工作进程及可选远程工作进程。Web 和桌面客户端连接容器服务。

Linux 命令保留 bubblewrap、命名空间、描述符绑定的可写路径及内部 seccomp，每个操作预先创建独立的委派 cgroup v2。容器所有者必须在服务死亡时清理执行，包括辅助进程加入前的窗口。普通取消仅影响自己的操作。默认 Docker/Helm 设置及只读 cgroup 未验证此路线。委派、权限和所有者死亡行为仍需实现与实际验证；RuntimeClass 名称或可写路径本身不够。不要使用特权容器、`CAP_SYS_ADMIN` 或全主机可写 cgroup 挂载。容器启动要求标准 Tini 作为 PID 1，在已验证的私有 PID 命名空间中直接监督 Ironloom，并具有私有 cgroup 视图及服务拥有的 cgroup v2 挂载。随后才可创建 `IRONLOOM_COMMAND_CGROUP_ROOT` 指定的固定 `/sys/fs/cgroup/commands` 基目录；不创建任意祖先路径。主进程退出时 runtime 必须终止容器。此本地检查不等于实际的所有者死亡清理验证。恢复保留原始命名空间、服务身份、委派根和作用域身份；新命名空间、租约过期或 Pod 缺失均不能证明旧容器已停止。

Linux 文件权限区分精确文件 `write_files` 与目录子树 `write_directories`。精确文件的创建、编辑、删除和移动通过原生文件工具完成；命令仅获得明确授权的目录挂载。可写目录拒绝硬链接，seccomp 禁止创建新硬链接。持久化路径所有权会保留至确认终止或完成协调，即使租约已经过期。完整运行时网关集成仍在进行。

Mac 命令采用 Seatbelt 和已接受的尽力清理策略。清理辅助进程、原始进程组和已知子进程，并加入输出任务后，可释放该操作的路径；遗漏或逃逸后代以及监督进程死亡后的清理仍是明确限制。结果、清理和当前权限分别保留。租约过期不证明清理，也不允许自动重放。不支持命令基础设施时，管理和配置仍可用。

生产 Alpine 目标保持不变。开发和全工作区验证使用 Debian/GNU；平台检查不能代替实际部署验证。

k3s 提案位于 `deploy/k3s/`。Helm 覆盖设置 `runtime.runtimeClassName`、`runtime.hostUsers`、`runtime.securityContext` 和 `runtime.commandCgroupRoot`，仅影响 runtime Deployment，不影响数据库、授权或初始化工作负载。默认 chart 保持不变。仅安装明确验证的 handler/节点配置；提案本身不代表执行验证完成。

## Ubuntu 24.04 及更高版本的主机

Ubuntu 默认阻止 bubblewrap 创建用户命名空间，因此 Linux 命令无法启动。请加载 Ironloom 附带的配置文件。它允许 `/usr/bin/bwrap` 创建用户命名空间；直接启动的其他程序仍会被拒绝。但任何本地用户仍可通过 bubblewrap 运行程序来获得用户命名空间。

```sh
sudo install -m 0644 deploy/apparmor/ironloom-bwrap /etc/apparmor.d/ironloom-bwrap
sudo apparmor_parser -r /etc/apparmor.d/ironloom-bwrap
```

如果无法加载该配置文件，备用方法是 `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0`。它会在整台机器上关闭 Ubuntu 的这项保护：任何用户运行的任何程序都可以创建用户命名空间。请优先使用配置文件。
