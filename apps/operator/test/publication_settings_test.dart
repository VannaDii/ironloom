import 'dart:convert';

import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:ironloom_operator/pages/publication_settings.dart';
import 'package:ironloom_operator/pages/settings_page.dart';

import 'validation_settings_test.dart' show settings, reveal;
import 'authentication_test.dart' show settleHttp;

void main() {
  testWidgets(
    'project editor sends exact destination through existing configuration API and CAS',
    (tester) async {
      Map<String, dynamic>? submitted;
      ConfigurationSnapshot? saved;
      final target = {
        'destination': {
          'repository': 'owner/output',
          'credential_id': 'selected',
          'branch': 'delivery/task',
          'base_branch': 'main',
        },
      };
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://publication.fixture/')),
        MockClient((request) async {
          expect(request.method, 'POST');
          expect(request.url.path, '/api/v1/configuration');
          submitted = jsonDecode(request.body) as Map<String, dynamic>;
          return http.Response(
            jsonEncode({
              ...settings('project-a'),
              'revision': '5',
              'publication': target,
            }),
            200,
          );
        }),
      );
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: SettingsPage(
              client: client,
              project: ProjectId('project-a'),
              settings: ConfigurationSnapshot.fromJson({
                ...settings('project-a'),
                'publication': target,
              }),
              onChanged: (value) => saved = value,
              reload: () async {},
            ),
          ),
        ),
      );
      await reveal(tester, 'Save publication destination');
      await tester.tap(find.text('Save publication destination'));
      await settleHttp(tester);
      expect(submitted!['project_id'], 'project-a');
      expect(submitted!['expected_revision'], '4');
      expect(submitted!['changes']['publication'], target);
      expect(saved!.publication!.destination!.repository.value, 'owner/output');
      await tester.pumpWidget(const SizedBox());
    },
  );
  testWidgets(
    'publication selection has no implicit target and preserves draft on failed save',
    (tester) async {
      final saved = <ProjectPublication>[];
      var fail = true;
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: SingleChildScrollView(
              child: PublicationSettings(
                value: null,
                onSave: (value) async {
                  if (fail) throw StateError('unavailable');
                  saved.add(value);
                },
              ),
            ),
          ),
        ),
      );
      expect(find.text('owner/output'), findsNothing);
      for (final entry in {
        'Publication repository (owner/repository)': 'owner/output',
        'Publication credential ID': 'selected',
        'Publication branch': 'delivery/task',
        'Pull request base branch': 'main',
      }.entries) {
        await tester.enterText(
          find.widgetWithText(TextField, entry.key),
          entry.value,
        );
      }
      await tester.ensureVisible(find.text('Save publication destination'));
      await tester.tap(find.text('Save publication destination'));
      await tester.pumpAndSettle();
      expect(saved, isEmpty);
      expect(find.text('owner/output'), findsOneWidget);
      fail = false;
      await tester.tap(find.text('Save publication destination'));
      await tester.pumpAndSettle();
      expect(saved.single.destination!.repository.value, 'owner/output');
      expect(saved.single.destination!.credentialId.value, 'selected');
      await tester.ensureVisible(find.text('Clear publication destination'));
      await tester.tap(find.text('Clear publication destination'));
      await tester.pumpAndSettle();
      expect(saved.last.destination, isNull);
      await tester.pumpWidget(const SizedBox());
    },
  );
}
