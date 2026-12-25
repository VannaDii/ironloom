# Quality Gates

Ironloom Cargo formatting, Clippy, tests, dependency policy, vulnerability audit, schemas, documentation build, Docker build, Helm render और SonarCloud analysis के माध्यम से strict validation बनाए रखता है।

## Local Gates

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

## Recipe Shortcuts

- `just external-probe` real bound runtime credentials का उपयोग करके GitHub source-of-truth repository state read करता है और SonarCloud quality तथा issue state poll करता है।
- `just gates` format, Clippy, tests, schemas, SonarCloud bootstrap script behavior, docs, Helm, dependency policy, और vulnerability audit के common local gates चलाता है। इसे हर system पर Docker चाहिए, क्योंकि script tests असली containers शुरू करते हैं।
- `just test` सभी features के साथ Rust tests चलाता है। Linux पर यह उस run के लिए PostgreSQL और OpenFGA शुरू करता है और बाद में उन्हें हटा देता है, इसलिए इसे Docker चाहिए, और `scripts/linux-test-setup.sh` एक बार चलाना होता है। Mac पर जिन tests को ये services चाहिए वे अभी छोड़ दिए जाते हैं, और output उनकी गिनती दिखाता है।
- `just test-linux` Lima के ज़रिए एक छोटी Ubuntu 24.04 वर्चुअल मशीन में, सामान्य उपयोगकर्ता के रूप में और delegated cgroup के अंदर, सभी features वाले परीक्षण चलाता है।
- Pull request के शीर्षक Conventional Commits के अनुसार होने चाहिए, क्योंकि शीर्षक ही `main` का commit बनता है। CI में `scripts/check-commit-messages.sh` इसकी जाँच करता है।

## Publishing Gates

- Docker Buildx `docker/ironloom-runtime/Dockerfile` build करता है।
- Helm `deploy/helm/ironloom` को OCI chart के रूप में publish करता है।
- GitHub Pages VitePress public site publish करता है।
- SonarCloud को `cargo llvm-cov` से Rust LCOV coverage और CI द्वारा enforce किए गए उसी lint command से generated Clippy JSON report मिलती है।
- SonarCloud docs-site files analyze करता है, लेकिन उन्हें coverage accounting से exclude करता है ताकि Rust LCOV quality gate signal बना रहे।
- SonarCloud scan के बाद CI scanner compute-engine task पूरा होने का इंतजार करता है और इसी run द्वारा upload किए गए analysis का quality gate status तथा हर condition print करता है। Pull request को उसके अपने quality gate से और branch push को उसी branch के gate से परखा जाता है; पुराना analysis या किसी दूसरी branch का result कभी नहीं गिना जाता।
- CI scan से पहले `vannadii_ironloom` SonarCloud project verify करता है, SonarCloud 404 लौटाए तो उसे create करता है, और SonarCloud main branch को GitHub default branch से align करता है। अगर target नाम वाली stale non-main branch पहले से मौजूद हो, तो CI SonarCloud main branch rename करने से पहले उस branch को delete करता है और result verify करता है।
- अगर SonarCloud के पास pull request का quality gate result नहीं है, तो वह fail होता है। जिस branch push का gate `NONE` है, उसे उसी analysis के measures के साथ organization default gate से परखा जाता है। Missing या unreadable values, unknown comparisons और violated conditions, सभी fail होते हैं।
- Runtime external probe भी SonarCloud `NONE` लौटाने पर वही organization default gate fallback उपयोग करता है, ताकि live probes quality gate को pending छोड़ने के बजाय passed या failed report करें।
- `SONAR_TOKEN` secret project create/read करने, main branch manage करने, analysis submit करने, quality gate पढ़ने, organization quality gates पढ़ने, और project measures पढ़ने में सक्षम होना चाहिए; उसे quality gates modify करने की permission नहीं चाहिए।
