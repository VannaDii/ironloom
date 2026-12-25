# योगदान

विकास और पूरे workspace की जाँच के लिए Debian पर Rust के साथ GNU/Linux का उपयोग करें। उत्पादन कंटेनर का target Alpine ही रहता है और उसके packaging तथा target-specific checks अलग से ज़रूरी हैं; GNU पर tests पास होना Alpine execution की qualification नहीं है। Alpine development build पास कराने के लिए pinned SDK को patch न करें और features बंद न करें। macOS compilation और command execution के अपने लागू checks हैं; इनमें से कोई भी check model initialization या inference की अनुमति नहीं देता।

Rust, `rust-toolchain.toml` और Docker builder दोनों में समर्थित `1.96` release line का उपयोग करता है, ताकि एक compiler patch पर रुकने के बजाय patch updates मिलें। Candidate की जाँच करते समय `rustup update 1.96` चलाएँ और `rustc --version` दर्ज करें। साप्ताहिक Dependabot updates में Cargo, runtime base images, documentation packages और GitHub Actions शामिल हैं; स्पष्ट अनुमति मिलने तक hosted workflows बंद रखें। संबंधित compiler, image और library बदलावों की साथ समीक्षा करें, मौजूदा लागू gates चलाएँ और जाँची गई lockfiles commit करें। नए समर्थित compiler पर जाते समय Rust release line और Docker builder साथ बदलें। SDK की exact revisions और सीमित policy exceptions तब तक न बदलें जब तक नए dependency graph की समीक्षा न हो; update proposal या compilation अकेले backend qualification नहीं हैं।

Changes publish करने से पहले Rust और documentation validation gates चलाएं।

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo deny check
cargo audit
npm run docs:build
```

Public contracts अपने owning crates के पास रहते हैं और `crates/*/schemas` के अंतर्गत committed schema files से represented होते हैं।

Public contract changes के बाद Rust contract types से schema files generate करें:

```sh
cargo run -p ironloom-schemas
```

Committed schema files में drift न हो, यह verify करें:

```sh
cargo run -p ironloom-schemas -- --check
```

## Documentation Development

VitePress development server चलाएं:

```sh
npm run docs:dev
```

Static site build करें:

```sh
npm run docs:build
```

जब functionality documented surface को प्रभावित करती है, तो उसी change में English source docs और सभी localized docs update करें।

## पैकेज में Metal मेटाडेटा सहायक

macOS निर्माण लक्ष्य Swift और SDK से `metal.swift` संकलित करते हैं; आर्किटेक्चर और परिनियोजन लक्ष्य Cargo/rustc से मेल खाते हैं। लक्ष्य उपकरण न मिलने पर निर्माण विफल होता है। वही बाइट समाहित होते हैं और स्टोरेज उन्हें मौजूदा निजी स्टेट रूट में परमाणु रूप से प्रकाशित और सत्यापित करता है। बदले बाइट, सिमलिंक और असुरक्षित अनुमतियाँ अस्वीकार होती हैं; ऑपरेटर मैनिफेस्ट या पथ चयन आवश्यक नहीं है। Linux Swift नहीं चलाता।

`embedded-mistral` केवल macOS पर पिन किए SDK की Metal संकलन सुविधा सक्षम करता है। एडाप्टर स्पष्ट CPU चयन और इस सुविधा के साथ संकलित macOS निर्माणों में स्पष्ट रूप से चुने गए Metal डिवाइस का समर्थन करता है; बैकएंड का स्वतः चयन या CPU पर वापसी नहीं होती। निर्माण और निष्कर्षण डिवाइस अवलोकन, मॉडल आरंभीकरण या इन्फरेंस नहीं करते और हार्डवेयर योग्यता प्रमाणित नहीं करते।

SDK की Metal सुविधा के लिए Xcode Metal Toolchain कंपाइलर भी आवश्यक है; केवल Swift सहायक को इसकी आवश्यकता नहीं है। Metal कंपाइलर न होना निर्माण विफलता है, शेडर संकलन बंद करने या CPU पर लौटने की अनुमति नहीं।

`just mac-build` वितरित की जाने वाली Mac सेवा को लोकल इंजन के साथ बनाता है। शुरू होते समय `ironloom serve` बताता है कि build में कौन से इंजन शामिल हैं, या `this build has no local engine` छापता है। यह पंक्ति केवल build के बारे में है: इससे यह पता नहीं चलता कि GPU मौजूद है या मॉडल लोड हो सकता है। Linux image में लोकल इंजन नहीं है।
