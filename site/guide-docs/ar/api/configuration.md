# API التهيئة

تحل تهيئة وقت التشغيل مع إعطاء الأولوية لقيم البيئة قبل قيم الإعداد المشفرة.

## بيئة الإعداد

| المتغير | مطلوب | الوصف |
| --- | --- | --- |
| `IRONLOOM_CONFIG_KEY` | نعم | مادة مفتاح 32 بايت بترميز Base64. مطلوبة قبل عرض مدخلات الإعداد. |
| `IRONLOOM_INSTALLER_TOKEN` | نعم | رمز يولده المشغل ومطلوب لإرسال تغييرات الإعداد. |
| `IRONLOOM_STATE_ROOT` | نعم | جذر الحالة لبيانات `.ironloom` وتخزين الإعداد المشفر. |

## بيئة وقت التشغيل

| المتغير | مطلوب للجاهزية | الوصف |
| --- | --- | --- |
| `IRONLOOM_PUBLIC_URL` | نعم | عنوان URL العام لوقت التشغيل. |
| `IRONLOOM_DISCORD_APPLICATION_ID` | نعم | معرف تطبيق Discord المستخدم لتفويض الخادم. |
| `IRONLOOM_DISCORD_TOKEN` | نعم | رمز Discord أو مرجع سر. |
| `IRONLOOM_DISCORD_PUBLIC_KEY` | نعم | مفتاح Discord العام أو مرجع سر. |
| `IRONLOOM_GITHUB_TOKEN` | نعم | رمز GitHub أو مرجع سر. |
| `IRONLOOM_SONARCLOUD_TOKEN` | نعم | رمز SonarCloud أو مرجع سر. |
| `IRONLOOM_SONARCLOUD_ORGANIZATION` | نعم | مؤسسة SonarCloud. |
| `IRONLOOM_SONARCLOUD_PROJECT_KEY` | نعم | مفتاح مشروع SonarCloud. |
| `IRONLOOM_OPENAI_API_KEY` | مطلوب أحد أساليب OpenAI | مفتاح OpenAI API. |
| `IRONLOOM_OPENAI_OAUTH_SESSION` | مطلوب أحد أساليب OpenAI | مرجع جلسة OpenAI OAuth. |

## ترتيب الحل

1. متغيرات البيئة.
2. ملف الإعداد المشفر في `${IRONLOOM_STATE_ROOT}/setup/config.enc.json`.
3. خطأ حقل وقت تشغيل مفقود.

تفشل القيم المطلوبة الفارغة بشكل مغلق.


تبني الصورة عميل Flutter للويب بالإصدار المثبت وتقدمه من `/usr/share/ironloom/operator`. يحدد `runtime.operatorAssetsRoot` قيمة `IRONLOOM_OPERATOR_ASSETS_ROOT`؛ احذف المتغير لخدمة API فقط. يجب أن يكون الدليل المطلق وملف الفهرس موجودين وقابلين للقراءة؛ لا ينشئهما بدء التشغيل. تتبع الملاحة `runtime.publicUrl` وبادئته وصيغتي الجذر بشرطة مائلة نهائية أو بدونها. تدعم طلبات GET/HEAD أنواع MIME ونطاقات البايتات دون تخزين مؤقت؛ تعيد الملفات المفقودة ومسارات API المجهولة 404. تعيد ملاحة SPA الفهرس. يمنع احتواء المسار الفعلي التجاوز وروابط الهروب الرمزية. تعمل الخدمة دون root أو قدرات إضافية أو كتابة في نظام الملفات الجذري؛ وهذا لا يؤهل عزل الأوامر أو GPU أو Mac أو التسجيل الحقيقي للاتصال الأصلي.
