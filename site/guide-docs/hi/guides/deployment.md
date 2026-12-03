# परिनियोजन

पैकेज किए गए Helm chart में निश्चित संस्करण वाले PostgreSQL 18 और OpenFGA शामिल हैं। Ironloom और OpenFGA के लिए अलग डेटाबेस और भूमिकाएँ हैं; डेटाबेस, सेवा स्थिति, प्रोजेक्ट और मॉडल अलग स्थायी वॉल्यूम उपयोग करते हैं। बाहरी डेटाबेस के लिए `postgresql.enabled=false` तथा `database.existingSecret` / `database.urlKey` दें। बाहरी OpenFGA के लिए `openfga.enabled=false`, स्पष्ट `openfga.url` और वैकल्पिक सेवा-टोकन secret दें। कनेक्शन विफल होने पर दूसरी स्थापना नहीं चुनी जाती। मूल होस्ट पर प्रबंधित निर्भरता आरंभ अभी अधूरा है।

नए Helm install पर `initialization.enabled=true` एक बार चलने वाली आरंभीकरण jobs बनाता है। Ironloom मौजूदा schema अस्वीकार करता है; OpenFGA का आधिकारिक initializer चलने से पहले उसका application डेटाबेस खाली होना चाहिए। Upgrade और pod restart ये jobs नहीं चलाते। पहले से आरंभ की गई स्थापना के लिए `initialization.enabled=false` रखें और वही स्थायी डेटा खोलें। आरंभीकरण सफल कराने के लिए डेटा या वॉल्यूम न मिटाएँ। प्रारंभिक bootstrap उसी एक प्रमाणित administrator को बनाए रखता है।

```mermaid
flowchart LR
  DB[(Fresh PostgreSQL)] --> Init[ironloom initialize]
  Init --> Service[ironloom serve]
  FGA[Configured OpenFGA] --> Service
  Service --> Account[Register and authenticate]
  Account --> Bootstrap[One-time bootstrap]
  Bootstrap --> Ready[Recover same-user initial grants]
```

इमेज निश्चित Flutter वेब क्लाइंट बनाकर `/usr/share/ironloom/operator` से देती है। `runtime.operatorAssetsRoot`, `IRONLOOM_OPERATOR_ASSETS_ROOT` सेट करता है; केवल API सेवा के लिए यह environment setting छोड़ दें। पूर्ण निर्देशिका और index पहले से मौजूद तथा पढ़ने योग्य होने चाहिए; startup उन्हें नहीं बनाता। नेविगेशन `runtime.publicUrl`, deployment prefix और अंत में slash वाले तथा बिना slash वाले root का पालन करता है। GET/HEAD में MIME और byte ranges बिना caching मिलते हैं; अनुपस्थित फ़ाइल और अज्ञात API route को 404 मिलता है। SPA navigation को index मिलता है। Canonical containment traversal और symlink escape रोकता है। सेवा root, अतिरिक्त capabilities और writable root filesystem के बिना चलती है; यह command namespaces, GPU, Mac या वास्तविक native relay enrollment की योग्यता नहीं सिद्ध करता।

मौजूदा setup secret में base64 में 32 बाइट का `IRONLOOM_CONFIG_KEY` दें। प्रारंभिक टोकन प्रमाणित bootstrap में एक बार खर्च होता है; यह पुनः उपयोग योग्य प्रशासक पासवर्ड नहीं है। खाते auth registration मार्ग से बनते हैं। आधार पथ वाला `runtime.publicUrl` और स्पष्ट धनात्मक `download.maxFileBytes` / `download.maxTransferBytes` सेट करें।

Chart रेंडर करने से परिनियोजन या inference qualification नहीं होती। स्थायी मूल और उनके मालिक अलग रखें। कनेक्शन या प्रमाणीकरण त्रुटि से बचने के लिए PVC न हटाएँ और स्थापना रीसेट न करें।


सेवा अब सार्वजनिक पथ पर कॉन्फ़िगरेशन, निर्देश, वार्तालाप इतिहास और पुनः चल सकने वाला SSE प्रदान करती है। SSE के लिए `Last-Event-ID` आवश्यक है; बफ़र भरने पर `ironloom.error` पुनः समन्वयन बताता है। कनेक्शन बंद होना निष्पादन रद्द नहीं करता। स्थिर `IRONLOOM_NODE_ID` और अलग पूर्ण पथ `IRONLOOM_PROJECTS_ROOT` / `IRONLOOM_MODELS_ROOT` दें; Helm अलग स्थायी वॉल्यूम देता है। अडैप्टर, सैंडबॉक्स और पूर्ण निष्पादन अभी जारी हैं।


Linux कमांड अलगाव अब अलग सहायक प्रक्रिया, bubblewrap नेमस्पेस, स्पष्ट लेखन पथ और seccomp का उपयोग करता है। अलगाव विफल होने पर कमांड नहीं चलता। नेटिव परीक्षण अलगाव, सिमलिंक अस्वीकृति और चाइल्ड प्रक्रिया सफ़ाई जाँचते हैं। कंटेनर में bubblewrap/Git और UID/GID 1000 हैं। पूर्ण वर्कफ़्लो, Alpine निष्पादन सत्यापन और Mac/GPU कार्य अभी अधूरे हैं।


डिस्पैच लीज़ में स्वामी नोड, सटीक सेवा इंस्टेंस और बढ़ता स्वामित्व फ़ेंस शामिल हैं। समाप्त लीज़ अपने आप नवीनीकृत या पुनः निष्पादित नहीं होती; अनसुलझी प्रक्रियाएँ या बाहरी बदलाव स्पष्ट रिकवरी रोकते हैं। सहायक प्रक्रिया शुरुआत से पैरेंट समाप्ति की जाँच करती है। नेटिव परीक्षण पास हैं, लेकिन इस होस्ट की डिफ़ॉल्ट Docker नीति नेमस्पेस बनाना रोकती है; कंटेनर वर्कर सुरक्षित रूप से निष्पादन रोकते हैं। पूर्ण वर्कफ़्लो अभी जारी है।

Linux में फ़ाइल अनुमतियाँ सटीक `write_files` और उपवृक्ष `write_directories` को अलग रखती हैं। सटीक फ़ाइल बनाना, संपादित करना, हटाना और स्थानांतरित करना मूल फ़ाइल उपकरणों से होता है; कमांड को केवल स्पष्ट निर्देशिका माउंट मिलते हैं। लिखने योग्य वृक्ष हार्ड लिंक अस्वीकार करते हैं और seccomp नए लिंक रोकता है। स्थायी पथ स्वामित्व पुष्टि किए गए समापन या समाधान तक रहता है, पट्टा समाप्त होने के बाद भी। पूर्ण रनटाइम गेटवे संयोजन अभी जारी है।

Linux command admission के लिए external supervisor और सीमित writable delegated cgroup v2 subtree चाहिए। Native systemd उदाहरण `deploy/systemd/ironloom.service` है: literal `IRONLOOM_COMMAND_SYSTEMD_UNIT` और absolute `IRONLOOM_COMMAND_CGROUP_ROOT` साथ सेट करें। production runner qualify करने से पहले वास्तविक unit/MainPID/cgroup membership, delegation, whole-unit stop, forced kill और finite stop policy सत्यापित होनी चाहिए। अनुपस्थित या गलत supervision में commands अनुपलब्ध रहते हैं; administration/configuration उपलब्ध रहते हैं। writable path या खाली cgroup अकेले owner-death qualification नहीं हैं। unit shutdown Ironloom और उसके command subgroups पर लागू है, अलग PostgreSQL/OpenFGA पर नहीं; सामान्य command cancellation केवल अपना subgroup रोकता है।

Default Docker/Helm security settings writable cgroup delegation या यह lifecycle qualification नहीं देते। container मार्ग को अभी supported init/runtime owner-death contract और केवल अपना delegated writable subtree चाहिए; privileged container, `CAP_SYS_ADMIN` या पूरे host का writable cgroup mount न उपयोग करें। Docker Desktop की Linux VM इस deployment सीमा का भाग है। production Alpine target नहीं बदलता; development और full-workspace validation Debian/GNU पर होते हैं।
