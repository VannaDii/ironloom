# Crate API

Ironloom 严格保持 crate 职责边界，使运行时编排与领域逻辑分离。

| Crate | 职责 |
| --- | --- |
| `ironloom-core` | 类型化 ID、仓库和分支原语、共享错误。 |
| `ironloom-service` | 经过验证的服务、认证、原生注册契约与注入接口，独立于运行时组合。 |
| `ironloom-config` | 基础设施、可编辑工厂配置及显式外部探测。 |
| `ironloom-artifacts` | 不可变工件信封和模式契约。 |
| `ironloom-storage` | 持久记录、私有加密、托管依赖及工作项产物索引。 |
| `ironloom-policy` | 失败关闭的策略决策。 |
| `ironloom-process-graph` | 类型化流程图验证和路由。 |
| `ironloom-queue` | 持久工作项生命周期契约。 |
| `ironloom-observability` | 审计和遥测记录。 |
| `ironloom-worktrees` | 本地 git worktree 安全。 |
| `ironloom-gates` | 关卡契约，以及带超时、工作目录、环境控制和捕获流的 allow-list 命令执行。 |
| `ironloom-workers` | 工作器请求/响应信封和进程内工作器注册表。 |
| `ironloom-supervisor` | 配置角色路由及工作器分发的纯规则。 |
| `ironloom-github` | GitHub 事实源 API 请求、HTTP transport，以及仓库、拉取请求和 check-run 投影。 |
| `ironloom-sonarcloud` | SonarCloud bootstrap、HTTP transport、质量门轮询和问题归一化。 |
| `ironloom-runtime` | 已认证服务组合、HTTP/SSE 和适配器生命周期。 |
