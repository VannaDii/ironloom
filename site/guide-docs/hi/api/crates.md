# Crate API

Ironloom crate responsibilities को strict रखता है ताकि runtime orchestration domain logic से अलग रहे।

| Crate | Responsibility |
| --- | --- |
| `ironloom-core` | Typed IDs, repository और branch primitives, shared errors. |
| `ironloom-service` | रनटाइम संयोजन से स्वतंत्र सत्यापित सेवा, प्रमाणीकरण, मूल पंजीकरण अनुबंध और इंजेक्ट किए गए पोर्ट। |
| `ironloom-config` | अवसंरचना और संपादन योग्य फ़ैक्टरी कॉन्फ़िगरेशन; स्पष्ट बाहरी प्रोब। |
| `ironloom-artifacts` | Immutable artifact envelopes और schema contracts. |
| `ironloom-storage` | स्थायी रिकॉर्ड, निजी एन्क्रिप्शन, प्रबंधित निर्भरताएँ और कार्य-आधारित आर्टिफ़ैक्ट इंडेक्स। |
| `ironloom-policy` | Fail-closed policy decisions. |
| `ironloom-process-graph` | Typed process graph validation और routing. |
| `ironloom-queue` | Durable work item lifecycle contracts. |
| `ironloom-observability` | Audit और telemetry records. |
| `ironloom-worktrees` | Local git worktree safety. |
| `ironloom-gates` | Gate contracts और allow-listed command execution, जिसमें timeout, working directory, environment controls और captured streams शामिल हैं। |
| `ironloom-workers` | Worker request/response envelopes और in-process worker registry. |
| `ironloom-supervisor` | कॉन्फ़िगर किए गए रोल रूटिंग और worker dispatch के शुद्ध नियम। |
| `ironloom-github` | GitHub source-of-truth API requests, HTTP transport, और repository, pull request, तथा check-run projections. |
| `ironloom-sonarcloud` | SonarCloud bootstrap, HTTP transport, quality gate polling और issue normalization. |
| `ironloom-runtime` | प्रमाणित सेवा संयोजन, HTTP/SSE और अडैप्टर जीवनकाल। |
