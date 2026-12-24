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

Linux सेवाएँ और worker containers, जिनमें k3s शामिल है, में चलते हैं; native Linux node आवश्यक नहीं है। Native macOS कई local workers और वैकल्पिक remote workers को समर्थन देता है। Web और desktop clients container सेवाओं से जुड़ते हैं।

Linux commands bubblewrap, namespaces, descriptor-bound writable paths और inner seccomp रखते हैं; हर operation के लिए delegated cgroup v2 पहले बनता है। Container owner को service death पर, helper enrollment से पहले भी, cleanup लागू करना चाहिए। सामान्य cancellation केवल अपना operation रोकता है। Default Docker/Helm settings और read-only cgroups इस route को qualify नहीं करते। Delegation, permissions और owner-death behavior का implementation तथा वास्तविक validation अभी बाकी है; RuntimeClass नाम या writable path अकेले पर्याप्त नहीं हैं। Privileged containers, `CAP_SYS_ADMIN` या host-wide writable cgroup mount न उपयोग करें। Startup को qualified private PID namespace में Ironloom का सीधा supervisor stock Tini PID 1, private cgroup view और service-owned cgroup-v2 mount चाहिए। इसके बाद ही `IRONLOOM_COMMAND_CGROUP_ROOT` द्वारा चुना fixed `/sys/fs/cgroup/commands` base बनाया जाता है; arbitrary ancestor paths नहीं बनते। Main process exit पर runtime को container समाप्त करना चाहिए। यह local check वास्तविक owner-death qualification नहीं है। Recovery original namespace, service identity, delegated root और scope identity रखती है; नया namespace, expired lease या missing Pod पुराने container के रुकने का प्रमाण नहीं है।

Linux में फ़ाइल अनुमतियाँ सटीक `write_files` और उपवृक्ष `write_directories` को अलग रखती हैं। सटीक फ़ाइल बनाना, संपादित करना, हटाना और स्थानांतरित करना मूल फ़ाइल उपकरणों से होता है; कमांड को केवल स्पष्ट निर्देशिका माउंट मिलते हैं। लिखने योग्य वृक्ष हार्ड लिंक अस्वीकार करते हैं और seccomp नए लिंक रोकता है। स्थायी पथ स्वामित्व पुष्टि किए गए समापन या समाधान तक रहता है, पट्टा समाप्त होने के बाद भी। पूर्ण रनटाइम गेटवे संयोजन अभी जारी है।

Mac commands Seatbelt और स्वीकृत best-effort cleanup उपयोग करते हैं। Helper, group और ज्ञात descendants का cleanup तथा output tasks join होने पर उस operation के paths छोड़े जा सकते हैं; छूटे या escaped descendants और supervisor death cleanup स्पष्ट सीमाएँ हैं। Result, cleanup और वर्तमान authority अलग रहते हैं। Lease expiry cleanup का प्रमाण या automatic replay की अनुमति नहीं है। Unsupported command infrastructure में administration/configuration उपलब्ध रहते हैं।

Production Alpine target नहीं बदलता। Development और full-workspace validation Debian/GNU पर होते हैं; platform checks वास्तविक deployment qualification का विकल्प नहीं हैं।

k3s proposal `deploy/k3s/` में है। Helm overlay के `runtime.runtimeClassName`, `runtime.hostUsers`, `runtime.securityContext` और `runtime.commandCgroupRoot` केवल runtime Deployment पर लागू होते हैं; database, authorization और initializer workloads नहीं बदलते। Default chart जस का तस है। केवल explicitly qualified handler/node configuration लगाएँ; proposal अकेले execution qualification नहीं है।

## Ubuntu 24.04 और बाद के होस्ट

Ubuntu डिफ़ॉल्ट रूप से bubblewrap को user namespace बनाने से रोकता है, इसलिए Linux commands शुरू नहीं हो सकते। Ironloom के साथ दिया गया प्रोफ़ाइल लोड करें। यह `/usr/bin/bwrap` को user namespaces बनाने देता है; बाकी प्रोग्राम सीधे शुरू करने पर अब भी रोके जाते हैं। फिर भी कोई भी स्थानीय उपयोगकर्ता bubblewrap के ज़रिए प्रोग्राम चलाकर user namespace पा सकता है।

```sh
sudo install -m 0644 deploy/apparmor/ironloom-bwrap /etc/apparmor.d/ironloom-bwrap
sudo apparmor_parser -r /etc/apparmor.d/ironloom-bwrap
```

यदि प्रोफ़ाइल लोड न हो सके, तो विकल्प है `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0`। यह पूरी मशीन पर Ubuntu की यह सुरक्षा बंद कर देता है: तब किसी भी उपयोगकर्ता का कोई भी प्रोग्राम user namespace बना सकता है। प्रोफ़ाइल को प्राथमिकता दें।
