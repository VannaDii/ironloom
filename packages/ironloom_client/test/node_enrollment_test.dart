import 'package:ironloom_client/ironloom_client.dart';
import 'package:test/test.dart';

void main() {
  test('enrollment requires provisioned references and cannot override service identity', () {
    final input = <String, Object?>{
      'command_id': 'enroll',
      'node_id': 'configured-node',
      'host_id': 'host',
      'public_key': 'public-key',
      'key_access_ref': 'key-ref',
      'protocol_revision': '1',
    };
    expect(EnrollNode.fromJson(input).nodeId.value, 'configured-node');
    for (final entry in <String, Object?>{
      'protocol_revision': '0',
      'public_key': '',
      'approved_by': 'forged-admin',
      'installation_id': 'foreign-installation',
    }.entries) {
      expect(
        () => EnrollNode.fromJson({...input, entry.key: entry.value}),
        throwsA(isA<ValidationErrors>()),
        reason: entry.key,
      );
    }
  });
}
