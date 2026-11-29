import 'dart:convert';

import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:test/test.dart';

void main() {
  test(
    'material purpose is explicit and cannot be inferred from token content',
    () {
      const text = '{"auth_mode":"chatgpt","tokens":"inert fixture"}';
      final token = CredentialMaterialInput.token(SecretInput(text));
      expect(token.toJson(), {'type': 'token', 'value': text});
      expect(token.kind, CredentialMaterialKind.token);
      final account = CredentialMaterialInput.chatgptOauth(
        SecretInput('protected fixture login'),
        inferenceConsent: true,
      );
      expect(account.toJson(), {
        'type': 'chatgpt_oauth',
        'completed_login': 'protected fixture login',
        'inference_consent': true,
      });
      expect('$token $account', isNot(contains(text)));
      expect('$account', isNot(contains('protected fixture login')));
    },
  );
  test(
    'strict material boundary rejects null, mixed fields and missing consent',
    () {
      for (final input in [
        'opaque-old-secret',
        null,
        {'type': 'token', 'value': null},
        {'type': 'token', 'value': 'fixture', 'completed_login': null},
        {'type': 'token', 'value': 'fixture', 'inference_consent': null},
        {
          'type': 'chatgpt_oauth',
          'completed_login': 'fixture',
          'inference_consent': true,
          'value': null,
        },
        {
          'type': 'chatgpt_oauth',
          'completed_login': 'fixture',
          'inference_consent': null,
        },
        {'type': 'chatgpt_oauth', 'completed_login': 'fixture'},
        {'type': 'token', 'value': 'fixture', 'other': 'fixture'},
      ]) {
        expect(
          () => CredentialMaterialInput.fromJson(input),
          throwsA(isA<ValidationErrors>()),
        );
      }
      expect(
        () => CredentialMaterialInput.chatgptOauth(
          SecretInput('fixture'),
          inferenceConsent: false,
        ),
        throwsA(
          isA<ValidationErrors>().having(
            (e) => e.fields.single.code,
            'code',
            'explicit_inference_consent_required',
          ),
        ),
      );
    },
  );
  test('credential caller submits typed material and source binding retains only its reference', () async {
    for (final material in [
      CredentialMaterialInput.token(SecretInput('opaque source token')),
      CredentialMaterialInput.chatgptOauth(
        SecretInput('completed login fixture'),
        inferenceConsent: true,
      ),
    ]) {
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://service.invalid/')),
        MockClient((request) async {
          final command = jsonDecode(request.body) as Map<String, dynamic>;
          expect(command['secret'], material.toJson());
          return http.Response(
            jsonEncode({
              'credential_id': 'selected',
              'owner': 'owner',
              'label': 'fixture',
              'material_kind': material.kind.toJson(),
              'revision': '1',
              'permissions': ['use_credential'],
            }),
            200,
          );
        }),
      );
      final summary = await client.credential(
        CredentialCommand(
          commandId: CommandId('create'),
          expectedRevision: Counter('0'),
          operation: CredentialOperation.create,
          label: ActorId('fixture'),
          secret: material,
          permissions: [],
          revoke: false,
        ),
      );
      expect(summary!.materialKind, material.kind);
      expect(summary.toJson().keys, isNot(contains('secret')));
      if (summary.materialKind == CredentialMaterialKind.token) {
        expect(
          SourceAccountBinding(
            host: ActorId('huggingface'),
            access: SourceAccountAccess.credential(summary.credentialId),
          ).toJson(),
          {
            'host': 'huggingface',
            'access': {'type': 'credential', 'credential_id': 'selected'},
          },
        );
      }
      client.close();
    }
  });
}
