# Configuration API

Runtime configuration environment values को encrypted setup values पर प्राथमिकता देकर resolve करता है।

## Setup Environment

| Variable | Required | Description |
| --- | --- | --- |
| `IRONLOOM_CONFIG_KEY` | Yes | Base64-encoded 32-byte key material. Setup inputs दिखाने से पहले required. |
| `IRONLOOM_INSTALLER_TOKEN` | Yes | Operator-generated token जो setup changes submit करने के लिए required है। |
| `IRONLOOM_STATE_ROOT` | Yes | `.ironloom` data और encrypted setup storage के लिए state root. |

## Runtime Environment

| Variable | Required For Readiness | Description |
| --- | --- | --- |
| `IRONLOOM_PUBLIC_URL` | Yes | Public runtime URL. |
| `IRONLOOM_DISCORD_APPLICATION_ID` | Yes | Server authorization के लिए Discord application ID. |
| `IRONLOOM_DISCORD_TOKEN` | Yes | Discord token या secret reference. |
| `IRONLOOM_DISCORD_PUBLIC_KEY` | Yes | Discord public key या secret reference. |
| `IRONLOOM_GITHUB_TOKEN` | Yes | GitHub token या secret reference. |
| `IRONLOOM_SONARCLOUD_TOKEN` | Yes | SonarCloud token या secret reference. |
| `IRONLOOM_SONARCLOUD_ORGANIZATION` | Yes | SonarCloud organization. |
| `IRONLOOM_SONARCLOUD_PROJECT_KEY` | Yes | SonarCloud project key. |
| `IRONLOOM_OPENAI_API_KEY` | One OpenAI method required | OpenAI API key. |
| `IRONLOOM_OPENAI_OAUTH_SESSION` | One OpenAI method required | OpenAI OAuth session reference. |

## Resolution Order

1. Environment variables.
2. `${IRONLOOM_STATE_ROOT}/setup/config.enc.json` पर encrypted setup file.
3. Missing runtime field error.

खाली required values fail closed करती हैं।


इमेज निश्चित Flutter वेब क्लाइंट बनाकर `/usr/share/ironloom/operator` से देती है। `runtime.operatorAssetsRoot`, `IRONLOOM_OPERATOR_ASSETS_ROOT` सेट करता है; केवल API सेवा के लिए यह environment setting छोड़ दें। पूर्ण निर्देशिका और index पहले से मौजूद तथा पढ़ने योग्य होने चाहिए; startup उन्हें नहीं बनाता। नेविगेशन `runtime.publicUrl`, deployment prefix और अंत में slash वाले तथा बिना slash वाले root का पालन करता है। GET/HEAD में MIME और byte ranges बिना caching मिलते हैं; अनुपस्थित फ़ाइल और अज्ञात API route को 404 मिलता है। SPA navigation को index मिलता है। Canonical containment traversal और symlink escape रोकता है। सेवा root, अतिरिक्त capabilities और writable root filesystem के बिना चलती है; यह command namespaces, GPU, Mac या वास्तविक native relay enrollment की योग्यता नहीं सिद्ध करता।

निर्भरता parser स्पष्ट external URL और managed चयन अलग रखता है; खाली URL अमान्य है और local fallback नहीं चुनता। Managed चयन को पूर्ण `IRONLOOM_STATE_ROOT` और encryption key चाहिए; managed PostgreSQL को `IRONLOOM_MANAGED_DATABASE_ROOT` भी चाहिए। External PostgreSQL के साथ managed OpenFGA को अलग `IRONLOOM_OPENFGA_DATABASE_URL` चाहिए। वैकल्पिक पूर्ण `IRONLOOM_POSTGRES_BIN_DIR` और `IRONLOOM_OPENFGA_BIN` स्थापित executable चुनते हैं; binary डाउनलोड नहीं होती। पूरी तरह external fresh initialization को local root, key या node identity नहीं चाहिए। Native lifecycle wiring अलग चरण में जारी है।

प्रबंधित निर्भरता लाइब्रेरी अब चुने हुए एंडपॉइंट और स्पष्ट जीवनकाल हैंडल लौटाती है; अंतिम `serve`/`initialize` संयोजन अभी बाकी है। `Serve` को मौजूदा प्रबंधित स्थिति चाहिए और वह कभी `initdb` या स्कीमा आरंभ नहीं करता। केवल स्पष्ट, नए भंडारण वाला `Initialize` PostgreSQL क्लस्टर और OpenFGA आरंभ कर सकता है; Ironloom स्कीमा आरंभ करना कॉल करने वाले की जिम्मेदारी है। केवल डेटाबेस आरंभ करने पर OpenFGA न चुना जाता है, न शुरू होता है। एन्क्रिप्टेड क्रेडेंशियल और निजी स्वामी, नियंत्रण व उपभोक्ता लॉक फ़ाइलें पुनः आरंभ के बाद बनी रहती हैं; OS लॉक वर्तमान प्रक्रिया के होते हैं और उसके बंद होने पर मुक्त हो जाते हैं। प्रबंधित PostgreSQL संस्करण 18 और डिफ़ॉल्ट रूप से ऐप तथा OpenFGA के लिए अलग भूमिकाएँ और डेटाबेस इस्तेमाल करता है; प्रबंधित OpenFGA तय संस्करण 1.23.0 के साथ स्थानीय लूपबैक पर चलता है। स्पष्ट रूप से चुना बाहरी OpenFGA भंडार नया, अलग स्वामित्व वाला स्कीमा इस्तेमाल कर सकता है: आरंभकर्ता चुने नामस्थान की जाँच करता है और Ironloom, सिस्टम या गैर-खाली स्कीमा को अन्य डेटा मिटाए बिना अस्वीकार करता है। बाहरी एंडपॉइंट विफल होने पर प्रबंधित सेवा पर स्वतः बदलाव नहीं होता। जुड़ने वाले उपभोक्ता स्वामी को नहीं रोकते; शटडाउन केवल ठीक पहचानी गई नई चाइल्ड प्रक्रियाएँ रोकता है जब कोई अन्य स्थानीय या देखा गया PostgreSQL उपभोक्ता न हो, और पुनर्प्राप्त या अनिश्चित प्रक्रियाएँ बचाता है। ये नियत परीक्षण Mac, नेटिव रिले या इन्फ़रेंस योग्यता सिद्ध नहीं करते। तय आरंभकर्ता स्पष्ट PostgreSQL URI चयनकर्ता `options=-c search_path=<schema>` स्वीकार करता है; असमर्थित या अनदेखे चयनकर्ता अस्वीकार होते हैं।
