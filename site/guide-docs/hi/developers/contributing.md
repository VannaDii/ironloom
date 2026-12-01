# योगदान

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
