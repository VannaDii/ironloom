# بوابات الجودة

يحافظ Ironloom على تحقق صارم من خلال تنسيق Cargo وClippy والاختبارات وسياسة الاعتماد وتدقيق الثغرات والمخططات وبناء الوثائق وبناء Docker وتصوير Helm وتحليل SonarCloud.

## البوابات المحلية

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

## اختصارات الوصفات

- يستخدم `just external-probe` بيانات اعتماد وقت التشغيل الحقيقية المربوطة لقراءة حالة مستودع GitHub كمصدر للحقيقة واستطلاع حالة الجودة والمشكلات في SonarCloud.
- يشغل `just gates` البوابات المحلية الشائعة للتنسيق وClippy والاختبارات والمخططات وسلوك bootstrap في SonarCloud والوثائق وHelm وسياسة الاعتماد وتدقيق الثغرات. يحتاج إلى Docker على كل الأنظمة، لأن اختبارات السكربتات تشغّل حاويات حقيقية.
- يشغّل `just test` اختبارات Rust بجميع الميزات. على Linux يبدأ PostgreSQL وOpenFGA لهذا التشغيل ثم يزيلهما بعده، لذلك يحتاج إلى Docker وإلى تشغيل `scripts/linux-test-setup.sh` مرة واحدة. على Mac تُتخطى حاليا الاختبارات التي تحتاج إلى هذه الخدمات، ويعرض الناتج عددها.
- يشغّل `just test-linux` الاختبارات بجميع الميزات في جهاز افتراضي صغير بنظام Ubuntu 24.04 عبر Lima، كمستخدم عادي داخل cgroup مفوّضة.
- يجب أن تتبع عناوين طلبات السحب Conventional Commits، لأن العنوان يصبح الالتزام على `main`. يتحقق `scripts/check-commit-messages.sh` من ذلك في CI.

## بوابات النشر

- يبني Docker Buildx ملف `docker/ironloom-runtime/Dockerfile`.
- ينشر Helm `deploy/helm/ironloom` كـ OCI chart.
- ينشر GitHub Pages موقع VitePress العام.
- يتلقى SonarCloud تغطية Rust LCOV من `cargo llvm-cov` وتقرير Clippy JSON مولدا من أمر lint نفسه الذي يفرضه CI.
- يحلل SonarCloud ملفات موقع الوثائق، لكنه يستبعدها من حساب التغطية حتى تبقى Rust LCOV إشارة quality gate.
- بعد فحص SonarCloud، ينتظر CI مهمة محرك الحوسبة للماسح ثم يطبع حالة quality gate وكل شرط للتحليل الذي رفعه هذا التشغيل. يُحكم على pull request ببوابة الجودة الخاصة به، وعلى الدفع إلى فرع ببوابة ذلك الفرع؛ ولا يُحتسب أبدا تحليل أقدم أو نتيجة فرع آخر.
- يتحقق CI من مشروع SonarCloud `vannadii_ironloom` قبل الفحص، وينشئه عندما يعيد SonarCloud الحالة 404، ويطابق الفرع الرئيسي في SonarCloud مع الفرع الافتراضي في GitHub. إذا كان فرع غير رئيسي قديم بالاسم الهدف موجودا بالفعل، يحذفه CI قبل إعادة تسمية الفرع الرئيسي في SonarCloud ويتحقق من النتيجة.
- يفشل pull request عندما لا توجد له نتيجة quality gate في SonarCloud. أما الدفع إلى فرع حالة بوابته `NONE` فيُحكم عليه ببوابة المؤسسة الافتراضية باستخدام مقاييس التحليل نفسه. وتؤدي القيم الغائبة أو غير المقروءة والمقارنات غير المعروفة والشروط المخالفة كلها إلى الفشل.
- يستخدم probe الخارجي في runtime fallback نفسه إلى بوابة المؤسسة الافتراضية عندما يعيد SonarCloud الحالة `NONE`، لذلك تبلغ probes المباشرة passed أو failed بدلا من ترك quality gate في حالة pending.
- يجب أن يتمكن سر `SONAR_TOKEN` من إنشاء/قراءة المشروع وإدارة الفرع الرئيسي وإرسال التحليل وقراءة quality gate وقراءة بوابات جودة المؤسسة وقراءة مقاييس المشروع؛ ولا يحتاج إلى صلاحية تعديل quality gates.
