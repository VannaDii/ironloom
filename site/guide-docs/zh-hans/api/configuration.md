# 配置 API

运行时配置的解析顺序是环境值优先，其次才是加密的设置值。

## 设置环境

| 变量 | 必需 | 描述 |
| --- | --- | --- |
| `IRONLOOM_CONFIG_KEY` | 是 | Base64 编码的 32 字节密钥材料。在显示设置输入之前必需。 |
| `IRONLOOM_INSTALLER_TOKEN` | 是 | 操作员生成的令牌，用于提交设置变更。 |
| `IRONLOOM_STATE_ROOT` | 是 | `.ironloom` 数据和加密设置存储的状态根目录。 |

## 运行时环境

| 变量 | 就绪所需 | 描述 |
| --- | --- | --- |
| `IRONLOOM_PUBLIC_URL` | 是 | 公共运行时 URL。 |
| `IRONLOOM_DISCORD_APPLICATION_ID` | 是 | 用于服务器授权的 Discord 应用 ID。 |
| `IRONLOOM_DISCORD_TOKEN` | 是 | Discord 令牌或密钥引用。 |
| `IRONLOOM_DISCORD_PUBLIC_KEY` | 是 | Discord 公钥或密钥引用。 |
| `IRONLOOM_GITHUB_TOKEN` | 是 | GitHub 令牌或密钥引用。 |
| `IRONLOOM_SONARCLOUD_TOKEN` | 是 | SonarCloud 令牌或密钥引用。 |
| `IRONLOOM_SONARCLOUD_ORGANIZATION` | 是 | SonarCloud 组织。 |
| `IRONLOOM_SONARCLOUD_PROJECT_KEY` | 是 | SonarCloud 项目键。 |
| `IRONLOOM_OPENAI_API_KEY` | 需要一种 OpenAI 方法 | OpenAI API 密钥。 |
| `IRONLOOM_OPENAI_OAUTH_SESSION` | 需要一种 OpenAI 方法 | OpenAI OAuth 会话引用。 |

## 解析顺序

1. 环境变量。
2. `${IRONLOOM_STATE_ROOT}/setup/config.enc.json` 中的加密设置文件。
3. 缺少运行时字段错误。

必需值为空时会失败关闭。


镜像构建固定版本的 Flutter 网页客户端，并从 `/usr/share/ironloom/operator` 提供文件。`runtime.operatorAssetsRoot` 设置 `IRONLOOM_OPERATOR_ASSETS_ROOT`；省略该环境变量即可仅提供 API。配置的绝对目录和索引必须已存在且可读；启动不会创建它们。导航遵循 `runtime.publicUrl` 及部署前缀，支持根路径末尾有无斜杠两种形式。GET/HEAD 支持 MIME 类型和字节范围且不缓存；缺失文件和未知 API 路径返回 404。SPA 导航返回索引。规范路径包含检查拒绝目录穿越和符号链接逃逸。服务无需 root、额外能力或可写根文件系统；这不代表命令命名空间、GPU、Mac 或真实原生 relay 注册已通过验证。

依赖配置解析器区分明确的外部 URL 与托管选择；显式空 URL 无效，且不会回退到本地服务。托管选择要求绝对路径 `IRONLOOM_STATE_ROOT` 和加密密钥；托管 PostgreSQL 还要求 `IRONLOOM_MANAGED_DATABASE_ROOT`。托管 OpenFGA 配合外部 PostgreSQL 时，必须提供独立的 `IRONLOOM_OPENFGA_DATABASE_URL`。可选的绝对路径 `IRONLOOM_POSTGRES_BIN_DIR` 和 `IRONLOOM_OPENFGA_BIN` 用于选择已安装程序，不会下载二进制文件。完全外部的首次初始化不要求本地目录、密钥或节点身份。服务命令现已使用选定依赖的生命周期管理。

`serve` 和 `initialize` 命令现在管理选定依赖的生命周期。`Serve` 要求已有托管状态，绝不运行 `initdb` 或初始化架构。只有显式的新存储 `Initialize` 才能创建 PostgreSQL 集群并初始化 OpenFGA；随后由 `initialize` 命令仅初始化全新的 Ironloom 架构。仅初始化数据库时不会选择或启动 OpenFGA。加密凭据及私有的所有者、控制和使用者锁文件在重启后保留；操作系统锁由当前进程持有，进程退出时释放。托管 PostgreSQL 使用版本 18，默认给应用与 OpenFGA 分配独立角色和数据库；托管 OpenFGA 使用固定版本 1.23.0，并仅监听回环地址。显式选定的外部 OpenFGA 存储也可使用全新且独立拥有的架构：初始化器检查选定命名空间，拒绝 Ironloom、系统或非空架构，不清除其他数据。外部端点失败绝不回退到托管服务。附加实例绝不停止所有者；只有在没有其他本地或已观察到的 PostgreSQL 使用者时，关闭流程才停止精确识别的本次新建子进程，并保留恢复或归属不确定的进程。这些确定性测试不代表 Mac、原生中继或推理资格验证。 固定版本的初始化器支持显式 PostgreSQL URI 选择器 `options=-c search_path=<schema>`；不支持或被忽略的选择器会被拒绝。

要完整初始化原生服务，请省略 `IRONLOOM_DATABASE_URL`，或通过 `IRONLOOM_OPENFGA_DATABASE_URL` 显式选择托管授权存储。仅初始化外部数据库仍只需数据库 URL 和安装令牌，不会启动 OpenFGA。在 `serve` 打开托管状态之前，私有状态及数据库根目录必须与可写项目及模型根目录分离，包括嵌套路径和已有符号链接别名。启动不会创建工作根目录。关闭托管依赖之前会先结束传输任务并关闭数据库连接池，启动失败时也如此。重复初始化会拒绝已有安装，而不会重置它。提供方和引擎接线、完整工具执行及最终交付仍在开发中。
