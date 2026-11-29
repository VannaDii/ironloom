# 运行时 HTTP API

认证服务使用 Tokio/Axum 和配置的部署基础路径。`ironloom serve` 打开所选的现有 PostgreSQL 安装。`ironloom initialize` 明确创建全新模式及一次性引导令牌状态，拒绝已有模式。存储故障或重启不会创建替代数据。

服务登录与推理提供者凭据分离。登录返回 `AuthenticatedSession`，设置 HttpOnly 的 `ironloom_session`，并通过 `ironloom_csrf` Cookie 和 `x-ironloom-csrf` 响应头提供 CSRF 证明。修改请求必须携带此请求头。Cookie 使用部署路径、SameSite=Lax，HTTPS 时启用 Secure。跨源请求被拒绝。OIDC 回调还需要绑定浏览器的一次性流程 Cookie。

| Method | Path | Contract / transport |
| --- | --- | --- |
| POST | `/api/v1/auth/register` | `LoginRequest`; initial `x-ironloom-setup-token`, later current administrator + CSRF |
| POST | `/api/v1/auth/local` | `LoginRequest` → `AuthenticatedSession` + cookies |
| GET | `/api/v1/auth/session` | Current `AuthenticatedSession`; no-store |
| POST | `/api/v1/auth/oidc/start` | `OidcStart` → authorization URL JSON + HttpOnly flow cookie |
| POST | `/api/v1/auth/oidc/callback` | `OidcCallback` → `AuthenticatedSession` + cookies |
| POST | `/api/v1/auth/bootstrap` | `BootstrapRedeem` → fixed `BootstrapState`; CSRF |
| POST | `/api/v1/auth/logout` | Revoke current session and clear cookies; CSRF |
| GET | `/healthz` | Process liveness, root path |
| GET | `/readyz` | Selected PostgreSQL and OpenFGA binding reachable; separate from execution setup, root path |

必需配置：`IRONLOOM_DATABASE_URL`、`IRONLOOM_OPENFGA_URL`、`IRONLOOM_CONFIG_KEY`（base64，32 字节）、`IRONLOOM_PUBLIC_URL` 和两项下载字节上限。仅明确初始化读取 `IRONLOOM_INSTALLER_TOKEN`。可选项包括 `IRONLOOM_OPENFGA_TOKEN` 及 `IRONLOOM_OIDC_CONNECTIONS`；后者为包含 `{id, issuer, client_id, client_secret, redirects}` 的 JSON 数组，回调地址必须与允许列表精确匹配。电子邮箱不作为身份依据。

角色执行、模型及源适配器连接、操作界面资源仍在实现中。这里的认证路由已实现，但整个软件工厂尚未完成。


历史分页必须明确指定前向或后向，可按轮次筛选；每页按时间正序返回，并绑定请求的事件水位。原生会话列表使用 `order=created_at`，仪表盘使用 `order=human_interaction`。本地设备绑定为空、被禁用或与角色限制无交集时，执行就绪状态为否。配置、指令和会话列表、快照及历史 HTTP 路由使用共享认证后端；完整运行时组合仍在开发中。


服务现在在公开部署路径下提供配置、指令、会话状态、历史和可重放 SSE。SSE 要求 `Last-Event-ID`；缓冲区溢出时发送 `ironloom.error` 并要求重新同步。断开连接或关闭传输不会取消执行。请配置稳定的 `IRONLOOM_NODE_ID` 和独立的绝对路径 `IRONLOOM_PROJECTS_ROOT` / `IRONLOOM_MODELS_ROOT`；Helm 提供独立持久卷。适配器、沙箱、托管依赖和完整执行仍在开发中。


Linux 命令隔离使用独立辅助进程、bubblewrap 命名空间、通过文件描述符固定的写入路径和 seccomp。隔离失败时绝不执行命令。原生 Linux 功能测试覆盖文件系统隔离、符号链接拒绝和后代进程清理。容器包含 bubblewrap/Git，使用 UID/GID 1000。完整工作流、Alpine 执行验证及 Mac/GPU 工作仍未完成。


调度租约绑定所属节点、确切服务实例和单调递增的所有权令牌。租约过期不会自动续租或重试；未停止的进程和未确认的外部变更会阻止显式恢复。沙箱辅助进程从启动阶段保护父进程终止。原生测试通过，但此主机默认 Docker 策略禁止创建命名空间，因此容器工作进程拒绝执行，尚未获得验证。完整调度工作流仍在开发中。


经验的 HTTP 读取、编辑、范围调整和删除命令按当前管理及共享权限检查，不要求访问私有来源。删除会移除内容，只保留供授权重试使用的无内容标识记录。后台恢复使用当前状态，不会恢复较旧的共享范围。工作流命令执行仍在开发中。

`GET /api/v1/projects?limit=100` 按人工交互时间返回当前授权的项目元数据，并提供不透明的 `after` 游标。存储不可用或属于远程节点的项目仍以 `storage: unavailable` 显示；读取目录不会创建替代目录。Git 可访问性检查不会运行钩子或推理。项目创建和源仓库配置仍在实现中。

`POST /api/v1/commands` 现在除经验管理外还支持持久化预算编辑。预算限制可独立于计划批准进行修改或关闭。记账计数和未知用量状态为只读；存在未结算风险时禁止更换货币。接受编辑后会原子保存快照事件和操作者回执，重试不会创建重复事件。其他执行命令仍在实现中。

人工输入、轮次指导和任务控制使用持久化命令接口。新输入会原子保存原始历史条目、轮次、任务、指令副本和所属节点的队列记录。命令重放会在检查可变轮次状态前返回原始结果。协调使用已启用的编排角色或标准产品经理，不增加入口设置或全局就绪条件。

快照提供可空的 `pause_requested`：没有活动任务时为空，没有待确认暂停时为 false，等待安全边界时为 true。确认暂停或终止前，持久化的请求、进程、变更和路径记录必须没有未完成活动。租约到期、流 EOF 和接受取消请求都不能证明终止。后台确认不会改变人工交互排序。

`GET /api/v1/assignments/{id}/instructions` 返回授权的指令副本及其已应用、已确认版本，即使工作区不可用。模板编辑保留对活动副本的明确选择。角色推理、问题与计划批准、工具与工作树执行以及最终运行时集成仍在进行。

配置新增 `endpoints`（提供商、API 基址、明确的协议和计费方式、流式输出、工具和用量支持及推理强度标签）与 `source_accounts`（主机及明确的匿名访问或凭据引用选择）。两者沿用 `/api/v1/configuration`，按作用域继承；仅替换显式提交的列表，空列表表示清空。端点 URL 拒绝内嵌凭据、查询参数、片段及远程明文 HTTP。端点缺失、计费不匹配或所选强度不受支持时，远程配置不具备执行条件；不会进行推理探测。下载私下保留所选源账户绑定；运行时回调集成仍在进行。

更改凭据的有效目标需要 `ReplaceCredential` 权限，包括受安装级配置更改影响的项目继承配置。正常执行检查 `UseCredential`；仅有使用权限不能将共享密钥转发到其他提供商 URL 或源主机。

本地配置保存 `local_binding`：不可变的 `inventory_id`、明确的相对 `weights` 路径、可选 `tokenizer`/`template` 和 `options: EngineLoadOptions`。缺少绑定时不具备执行条件；不会默认选择第一个文件或替换模型、引擎及设备。`ModelFilesQuery` 选择库存 ID 或完整的主机、仓库和版本，返回有界元数据页。经过身份验证的 `GET /api/v1/models/files` 已提供确切来源修订或已验证库存的元数据；仅查询元数据不代表安装已通过验证，公开结果仅含路径、可选大小、SHA-256 和校验来源，不含下载 URL。Kaggle 归档的权重从解压后的库存中选择。

轮次顺序和生命周期结果按实际服务事件水位持久保存。存储支持双向遍历、包含反向锚点及按存储顺序精确查询有界项目 ID；拒绝其他作用域、缺失或未来的锚点。输入及重放返回前会建立任务与项目的父级关系，失败时保留持久恢复意图。API 密钥端点支持声明的非流式响应；符合条件的账户端点仍须流式输出。原生回调组合尚待完成。


`GET /api/v1/credentials` 只返回当前认证操作员有权查看、使用或管理的凭据的不透明元数据。`POST /api/v1/credentials` 接受 `CredentialCommand`，用于私有创建、替换、明确共享或撤销权限及删除，并执行 CSRF、命令重放和修订检查。使用、替换、共享和删除权限彼此独立；查看权限不授予使用权限。密钥材料按不可变的所有者和资源身份加密，不会出现在读取响应、审计记录或工作者上下文中。删除会清除密钥并保留身份墓碑。中断的权限写入按锁定的当前元数据恢复，旧重试不会恢复已撤销的共享权限。

原生控制回调保留导入者现有的服务会话，并检查其当前权限及撤销状态。导入仅接受当前受保护的 ChatGPT 注册文件（`auth_mode: chatgpt`、`tokens.access_token`、`refresh_token`、`id_token`、`account_id` 和 `oauth_provenance.issuer`/`client_id`）；拒绝 API 密钥及其他认证模式。账户令牌与中继令牌保持加密，并与推理凭据分开。启用、禁用、替换及删除都会递增认证代次，旧回调无法恢复已停用的连接。删除仍保留代次墓碑。运行时传输组合仍在进行；这些回调并不代表已完成真实注册或平台验证。

OAuth 刷新在 HTTP 429 时保留精确的 `Retry-After` 值，并将暂时的 HTTP 5xx 报告为不可用。无效授权及 HTTP 401/403 仍属于认证失败；这些失败都不会替换已存账户。

带有 `Retry-After` 的 HTTP 503 也保留该精确延迟；其他暂时的 5xx 响应仍报告为不可用。

原生启动在同一持久化项目命令事务中检查模型、提供方和推理强度条件。空对话没有已选角色，因此拒绝非空覆盖。重连按用户、请求键和内容指纹保留首个命令；后续快照版本不会重建它。每次重放都检查当前会话及资源权限。完成内容必须对应精确的已存终结事件及历史水位：失败的部分文本不算完成，工具结果必须匹配原始调用及已记录的成功或失败。

原生中继与查看器回调使用同一已映射服务会话，以及当前注册代次的事务锁。中继序号、分块确认、订阅游标和查看位置在重启后保留；中继游标与服务事件水位保持独立。发送时重新检查当前资源权限。查看权限被拒绝时，只清退该查看器排队的传输消息，不取消工作、不删除对话历史，也不阻塞无关流。提示标识及比较交换更新使重试保持幂等。断开查看器不会完成或停止任务。这些确定性回调测试不代表已验证真实中继、原生客户端、macOS 或真实推理。


可信来源回调绑定当前会话、项目、明确选择的来源账户和凭据修订。每次请求都会重新检查访问权限，并且仅向所选官方 HTTPS 主机提供凭据。替换或删除凭据、更改绑定或结束会话都会使已捕获的回调失效；已配置的访问失败时不会退回匿名访问。

GET `/api/v1/models/files` 返回某一确切来源修订或已验证安装的非机密分页元数据。续页绑定项目、当前账户、凭据与配置修订、选择条件、页面大小和完整文件列表；过期页面会被拒绝。来源请求结束后会再次检查权限。Hugging Face 验证返回的提交，ModelScope 要求完整提交标识，Kaggle 使用确切数字版本。无法确定的修订许可证仍标为未知。Kaggle 归档内容仅在解压并验证后可选。文件路径相对于确切安装根目录。操作员分别选择权重、分词器和模板；明确设置的上下文、并发、草稿模型、缓存和加速器选项会保留。更换安装会清除旧文件选择；访问不可用或被撤销时无法保存绑定。


拥有执行权的响应边界在调用提供方前持久化原始推理、工作者和轮次身份，重新检查配置的角色、模型档案、已复制指令和当前权限，并独立于查看者或等待调用方持续读取输出。累计用量快照采用替换而非相加。失败、其他工作者的事件或 EOF 会保留不确定的执行所有权；取消请求不代表已确认停止。问题和计划发布仅在执行静止时暂停并释放执行声明。回答与批准绑定原始轮次和确切修订；服务根据范围、假设、验收标准、所选模型档案和权限计算计划哈希。修订计划会清除旧批准，重放旧的已接受命令不会批准新计划。暂停时回答问题不会自动恢复工作。预算编辑独立于计划修订和批准。完整角色工具调度与运行时组合仍在实现。

聚焦的角色对话持久保存原始任务说明、已准备请求及匹配的工具结果。每个决策边界刷新复制的指令、当前有权访问的经验和任务回答；子角色获得自己的任务说明和当前计划，而非其他角色的对话记录。带类型的 `workflow` 工具提出问题、精确计划修订、已配置角色委派及任务结果。调用身份在等待人工决定和重启后保持稳定；只有已完成响应才能提供可执行提议。子角色写入范围要求精确批准的计划范围、模型配置和权限，且拒绝与其他活跃角色重叠的路径。角色结果不会完成整个任务或授权交付。完整调度器、文件及命令工具、最终检查和运行时组合仍在实现中。
