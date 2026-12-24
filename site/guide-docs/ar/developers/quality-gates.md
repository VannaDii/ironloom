# بوابات الجودة

يحافظ Ironloom على تحقق صارم من خلال تنسيق Cargo وClippy والاختبارات وسياسة الاعتماد وتدقيق الثغرات والمخططات وبناء الوثائق وبناء Docker وتصوير Helm وتحليل SonarCloud.

## البوابات المحلية

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo run -p ironloom-schemas -- --check
cargo deny check
cargo audit
just scripts-test
npm run docs:build
helm lint deploy/helm/ironloom
helm template ironloom deploy/helm/ironloom
```

## اختصارات الوصفات

- يستخدم `just external-probe` بيانات اعتماد وقت التشغيل الحقيقية المربوطة لقراءة حالة مستودع GitHub كمصدر للحقيقة واستطلاع حالة الجودة والمشكلات في SonarCloud.
- يشغل `just gates` البوابات المحلية الشائعة للتنسيق وClippy والاختبارات والمخططات وسلوك bootstrap في SonarCloud والوثائق وHelm وسياسة الاعتماد وتدقيق الثغرات.
- يشغّل `just test-linux` الاختبارات بالميزات الافتراضية في جهاز افتراضي صغير بنظام Ubuntu 24.04 عبر Lima، كمستخدم عادي داخل cgroup مفوّضة.
- يجب أن تتبع عناوين طلبات السحب Conventional Commits، لأن العنوان يصبح الالتزام على `main`. يتحقق `scripts/check-commit-messages.sh` من ذلك في CI.

## بوابات النشر

- يبني Docker Buildx ملف `docker/ironloom-runtime/Dockerfile`.
- ينشر Helm `deploy/helm/ironloom` كـ OCI chart.
- ينشر GitHub Pages موقع VitePress العام.
- يتلقى SonarCloud تغطية Rust LCOV من `cargo llvm-cov` وتقرير Clippy JSON مولدا من أمر lint نفسه الذي يفرضه CI.
- يحلل SonarCloud ملفات موقع الوثائق، لكنه يستبعدها من حساب التغطية حتى تبقى Rust LCOV إشارة quality gate.
- بعد فحص SonarCloud، ينتظر CI مهمة محرك الحوسبة للماسح ثم يطبع حالة quality gate المصادق عليها وكل شرط في سجل workflow.
- يتحقق CI من مشروع SonarCloud `vannadii_ironloom` قبل الفحص، وينشئه عندما يعيد SonarCloud الحالة 404، ويطابق الفرع الرئيسي في SonarCloud مع الفرع الافتراضي في GitHub. إذا كان فرع غير رئيسي قديم بالاسم الهدف موجودا بالفعل، يحذفه CI قبل إعادة تسمية الفرع الرئيسي في SonarCloud ويتحقق من النتيجة.
- إذا أعاد SonarCloud الحالة `NONE` لأن المشروع غير مرتبط ببوابة جودة، يفرض CI بوابة المؤسسة الافتراضية على مقاييس المشروع المصادق عليها ويفشل مغلقا عند غياب المقاييس أو مخالفة الشروط.
- يستخدم probe الخارجي في runtime fallback نفسه إلى بوابة المؤسسة الافتراضية عندما يعيد SonarCloud الحالة `NONE`، لذلك تبلغ probes المباشرة passed أو failed بدلا من ترك quality gate في حالة pending.
- يجب أن يتمكن سر `SONAR_TOKEN` من إنشاء/قراءة المشروع وإدارة الفرع الرئيسي وإرسال التحليل وقراءة quality gate وقراءة بوابات جودة المؤسسة وقراءة مقاييس المشروع؛ ولا يحتاج إلى صلاحية تعديل quality gates.
