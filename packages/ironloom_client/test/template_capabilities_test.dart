import 'dart:convert';

import 'package:ironloom_client/ironloom_client.dart';
import 'package:test/test.dart';

void main() {
  final engine = EngineIdentity(
    name: ActorId('scripted'),
    version: ActorId('pinned'),
    backend: ActorId('cpu'),
    configurationHash: ActorId('configuration'),
  );
  TemplateCapabilities facts({String? digest, List<ActorId>? efforts}) =>
      TemplateCapabilities(
        templateSha256: ActorId(digest ?? List.filled(32, 'aB').join()),
        engine: engine,
        interpreter: ActorId('jinja-build'),
        tools: CapabilitySupport.supported,
        reasoningEfforts: efforts,
      );

  test('constructor and direct decoder reject invalid digest and duplicate efforts', () {
    for (final field in ['template_sha256', 'reasoning_efforts']) {
      final failure = throwsA(
        isA<ValidationErrors>().having(
          (error) => error.fields.single.field,
          'field',
          field,
        ),
      );
      expect(
        () => facts(
          digest: field == 'template_sha256' ? 'not-a-digest' : null,
          efforts: field == 'reasoning_efforts'
              ? [ActorId('high'), ActorId('high')]
              : null,
        ),
        failure,
      );
      final invalid = facts().toJson();
      invalid[field] = field == 'template_sha256'
          ? 'not-a-digest'
          : ['high', 'high'];
      expect(() => TemplateCapabilities.fromJson(invalid), failure);
      expect(
        () => decode(jsonEncode(invalid), TemplateCapabilities.fromJson),
        failure,
      );
    }
  });

  test('exact identities and unknown versus known-none survive immutable roundtrip', () {
    final unknown = facts();
    final efforts = <ActorId>[];
    final knownNone = facts(efforts: efforts);
    efforts.add(ActorId('high'));
    expect(unknown.reasoningEfforts, isNull);
    expect(knownNone.reasoningEfforts, isEmpty);
    expect(
      () => knownNone.reasoningEfforts!.add(ActorId('high')),
      throwsUnsupportedError,
    );
    final restored = TemplateCapabilities.fromJson(knownNone.toJson());
    expect(restored.toJson(), knownNone.toJson());
    expect(restored.engine.toJson(), engine.toJson());
    expect(restored.interpreter.value, 'jinja-build');
    expect(restored.templateSha256.value, List.filled(32, 'aB').join());
  });
}
