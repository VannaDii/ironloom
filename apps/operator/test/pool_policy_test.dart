import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:ironloom_operator/pages/pool_policy_editor.dart';
import 'package:ironloom_operator/pages/settings_page.dart';

import 'validation_settings_test.dart' show settings, reveal;

PoolPolicyConfiguration policy() => PoolPolicyConfiguration(
  poolId: DeviceId('physical'),
  headroomBytes: Counter('0'),
  concurrency: Counter('2'),
  observationMaxAgeMs: Counter('900'),
);

void main() {
  testWidgets(
    'pool editor has no defaults and validates, saves, and removes explicit values',
    (tester) async {
      final saved = <PoolPolicyConfiguration?>[];
      Future<void> show(PoolPolicyConfiguration? value) => tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: PoolPolicyEditor(
              pool: DeviceId('physical'),
              value: value,
              onSave: (policy) async {
                saved.add(policy);
              },
            ),
          ),
        ),
      );
      await show(null);
      expect(
        tester
            .widgetList<TextField>(find.byType(TextField))
            .map((field) => field.controller!.text),
        ['', '', ''],
      );
      await tester.tap(find.text('Save pool policy'));
      await tester.pumpAndSettle();
      expect(saved, isEmpty);
      await tester.enterText(
        find.widgetWithText(TextField, 'Pool headroom (bytes)'),
        '0',
      );
      await tester.enterText(
        find.widgetWithText(TextField, 'Shared pool concurrency'),
        '0',
      );
      await tester.enterText(
        find.widgetWithText(
          TextField,
          'Observation maximum age (milliseconds)',
        ),
        '900',
      );
      await tester.tap(find.text('Save pool policy'));
      await tester.pumpAndSettle();
      expect(saved, isEmpty);
      await tester.enterText(
        find.widgetWithText(TextField, 'Shared pool concurrency'),
        '2',
      );
      await tester.tap(find.text('Save pool policy'));
      await tester.pumpAndSettle();
      expect(saved.single!.toJson(), policy().toJson());
      await show(policy());
      await tester.tap(find.text('Remove pool policy'));
      await tester.pumpAndSettle();
      expect(saved.last, isNull);
    },
  );
  testWidgets(
    'installation settings save through configuration; project policy stays read-only',
    (tester) async {
      tester.view.physicalSize = const Size(1200, 4000);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      final sent = <Map<String, dynamic>>[];
      final base = {
        ...settings('project'),
        'project_id': null,
        'pool_policies': [policy().toJson()],
      };
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://policy.fixture/')),
        MockClient((request) async {
          sent.add(jsonDecode(request.body) as Map<String, dynamic>);
          return http.Response(
            jsonEncode({
              ...base,
              'revision': '5',
              'pool_policies': sent.last['changes']['pool_policies'],
            }),
            200,
          );
        }),
      );
      Future<void> show(ProjectId? project) => tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: SettingsPage(
              client: client,
              settings: ConfigurationSnapshot.fromJson({
                ...base,
                'project_id': project?.value,
              }),
              project: project,
              onChanged: (_) {},
              reload: () async {},
            ),
          ),
        ),
      );
      await show(null);
      await reveal(tester, 'Save pool policy');
      await tester.tap(find.text('Save pool policy'));
      await tester.pumpAndSettle();
      expect(sent.single['project_id'], isNull);
      expect(sent.single['expected_revision'], '4');
      expect(sent.single['changes']['pool_policies'], [policy().toJson()]);
      await show(ProjectId('project'));
      await reveal(
        tester,
        'Installation-wide settings are read-only in a project.',
      );
      expect(find.byType(PoolPolicyEditor), findsNothing);
      expect(find.textContaining('Pool physical: headroom'), findsOneWidget);
      expect(sent, hasLength(1));
      client.close();
    },
  );
}
