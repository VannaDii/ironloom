import 'dart:convert';

import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:test/test.dart';

Map<String, Object?> policy() => {
  'pool_id': 'physical',
  'headroom_bytes': '0',
  'concurrency': '2',
  'observation_max_age_ms': '900',
};

void main() {
  test(
    'pool policy decoding requires explicit limits and one authority per pool',
    () {
      final valid = PoolPolicyConfiguration.fromJson(policy());
      expect(valid.headroomBytes.toJson(), '0');
      for (final field in ['concurrency', 'observation_max_age_ms']) {
        expect(
          () => PoolPolicyConfiguration.fromJson({...policy(), field: '0'}),
          throwsA(isA<ValidationErrors>()),
        );
      }
      for (final field in policy().keys) {
        final missing = policy()..remove(field);
        expect(
          () => PoolPolicyConfiguration.fromJson(missing),
          throwsA(anything),
        );
      }
      expect(
        () => ConfigurationChange(poolPolicies: [valid, valid]),
        throwsA(isA<ValidationErrors>()),
      );
      expect(
        () => ConfigurationCommand(
          commandId: CommandId('project'),
          projectId: ProjectId('project'),
          expectedRevision: Counter('1'),
          changes: ConfigurationChange(poolPolicies: [valid]),
        ),
        throwsA(isA<ValidationErrors>()),
      );
    },
  );
  test('actual configuration transport decodes and sends explicit installation policy', () async {
    final client = IronloomClient(
      ServerConnection(Uri.parse('https://policy.fixture/')),
      MockClient((request) async {
        final command = jsonDecode(request.body) as Map<String, dynamic>;
        expect(command['project_id'], isNull);
        expect(command['changes']['pool_policies'], [policy()]);
        return http.Response(
          jsonEncode({
            'project_id': null,
            'revision': '3',
            'roles': <Object?>[],
            'models': <Object?>[],
            'device_preferences': <Object?>[],
            'endpoints': <Object?>[],
            'source_accounts': <Object?>[],
            'pool_policies': [policy()],
            'discovered_devices': <Object?>[],
            'execution_ready': false,
            'unmet_prerequisites': ['role_models'],
          }),
          200,
        );
      }),
    );
    final snapshot = await client.configure(
      ConfigurationCommand(
        commandId: CommandId('save-policy'),
        expectedRevision: Counter('2'),
        changes: ConfigurationChange(
          poolPolicies: [PoolPolicyConfiguration.fromJson(policy())],
        ),
      ),
    );
    expect(snapshot.poolPolicies.single.toJson(), policy());
    client.close();
  });
}
