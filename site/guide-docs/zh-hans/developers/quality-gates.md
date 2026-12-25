# 质量关卡

Ironloom 通过 Cargo 格式化、Clippy、测试、依赖策略、漏洞审计、模式、文档构建、Docker 构建、Helm 渲染和 SonarCloud 分析保持严格验证。

## 本地关卡

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
just test
cargo run -p ironloom-schemas -- --check
cargo deny check
cargo audit
just scripts-test
npm run docs:build
helm lint deploy/helm/ironloom
helm template ironloom deploy/helm/ironloom
```

## 配方快捷命令

- `just external-probe` 使用真实绑定的运行时凭据读取 GitHub 事实源仓库状态，并轮询 SonarCloud 质量和问题状态。
- `just gates` 运行常用本地关卡：格式化、Clippy、测试、schema、SonarCloud bootstrap 脚本行为、docs、Helm、依赖策略和漏洞审计。它在所有系统上都需要 Docker，因为脚本测试会启动真实的容器。
- `just test` 运行启用全部功能的 Rust 测试。在 Linux 上，它会为本次运行启动 PostgreSQL 和 OpenFGA，并在结束后将其移除，因此需要 Docker，并需先运行一次 `scripts/linux-test-setup.sh`。在 Mac 上，需要这些服务的测试目前会被跳过，输出中会显示其数量。
- `just test-linux` 通过 Lima 在小型 Ubuntu 24.04 虚拟机中，以普通用户身份在委派的 cgroup 内运行启用全部功能的测试。
- 拉取请求标题必须符合 Conventional Commits，因为标题会成为 `main` 上的提交。CI 使用 `scripts/check-commit-messages.sh` 进行检查。

## 发布关卡

- Docker Buildx 构建 `docker/ironloom-runtime/Dockerfile`。
- Helm 将 `deploy/helm/ironloom` 作为 OCI chart 发布。
- GitHub Pages 发布 VitePress 公共站点。
- SonarCloud 接收来自 `cargo llvm-cov` 的 Rust LCOV 覆盖率，以及由 CI 强制执行的同一 lint 命令生成的 Clippy JSON 报告。
- SonarCloud 会分析文档站点文件，但将它们排除在覆盖率计算之外，使 Rust LCOV 仍然作为质量门信号。
- SonarCloud 扫描之后，CI 会等待 scanner 的计算引擎任务完成，并打印本次运行所上传分析的质量门状态和每个条件。拉取请求按其自身的质量门判定，分支推送按该分支的质量门判定；较早的分析或其他分支的结果绝不计入。
- CI 会在扫描前验证 SonarCloud 项目 `vannadii_ironloom`，在 SonarCloud 返回 404 时创建它，并将 SonarCloud 主分支与 GitHub 默认分支对齐。如果已经存在同名的非主分支，CI 会先删除该分支，再重命名 SonarCloud 主分支并验证结果。
- 如果 SonarCloud 没有某个拉取请求的质量门结果，该拉取请求会失败。质量门为 `NONE` 的分支推送会使用同一分析的度量，按组织默认质量门判定。缺失或无法读取的值、未知的比较方式以及违反的条件都会导致失败。
- 当 SonarCloud 返回 `NONE` 时，运行时外部探测也使用相同的组织默认质量门 fallback，因此实时探测会报告 passed 或 failed，而不是让质量门保持 pending。
- `SONAR_TOKEN` 密钥必须能够创建/读取项目、管理主分支、提交分析、读取质量门、读取组织质量门并读取项目度量；它不需要修改质量门的权限。
