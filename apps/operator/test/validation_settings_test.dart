import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:ironloom_operator/pages/settings_page.dart';
import 'package:ironloom_operator/pages/validation_settings.dart';
import 'package:ironloom_operator/widgets.dart';

import 'authentication_test.dart' show settleHttp;

Map<String, Object?> settings(String project) => {
  'project_id': project,
  'revision': '4',
  'validation': null,
  'validation_revision': null,
  'roles': [
    {
      'role_id': 'custom-review',
      'name': 'Fixture reviewer',
      'enabled': true,
      'model_profile_id': 'profile',
      'reasoning_applicable': false,
      'reasoning_effort': null,
      'device_bindings': [],
      'instructions_id': 'review-copy',
    },
  ],
  'models': [
    {
      'profile_id': 'profile',
      'provider': 'fixture',
      'model_id': 'selected',
      'generation_controls': {
        'max_output_tokens': '100',
        'max_duration_ms': '1000',
        'repetition_window': '20',
      },
      'credential_id': null,
      'billing': 'api_key',
      'engine': null,
      'device_bindings': [],
    },
  ],
  'device_preferences': [],
  'endpoints': [],
  'source_accounts': [],
  'pool_policies': <Object?>[],
  'discovered_devices': [],
  'execution_ready': false,
  'unmet_prerequisites': ['fixture-unavailable'],
};

Future<void> reveal(WidgetTester tester, String text) async {
  await tester.scrollUntilVisible(
    find.text(text),
    300,
    scrollable: find
        .descendant(
          of: find.byType(PageBody),
          matching: find.byType(Scrollable),
        )
        .first,
  );
  await tester.ensureVisible(find.text(text));
  await tester.pumpAndSettle();
}

void main() {
  testWidgets(
    'project settings retain exact gate and reviewer draft through failed real save and retry',
    (tester) async {
      tester.view.physicalSize = const Size(1200, 4000);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      final submitted = <Map<String, dynamic>>[];
      ConfigurationSnapshot? saved;
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://settings.fixture/')),
        MockClient((request) async {
          expect(request.method, 'POST');
          final command = jsonDecode(request.body) as Map<String, dynamic>;
          submitted.add(command);
          if (submitted.length == 1) return http.Response('', 503);
          return http.Response(
            jsonEncode({
              ...settings('project-a'),
              'revision': '5',
              'validation_revision': '5',
              'validation': command['changes']['validation'],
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
              settings: ConfigurationSnapshot.fromJson(settings('project-a')),
              project: ProjectId('project-a'),
              onChanged: (value) => saved = value,
              reload: () async {},
            ),
          ),
        ),
      );
      await reveal(tester, 'Add required check');
      expect(
        find.textContaining('Validation is not configured.'),
        findsOneWidget,
      );
      await tester.ensureVisible(
        find.widgetWithText(DropdownButtonFormField<String>, 'Reviewer role'),
      );
      await tester.tap(
        find.widgetWithText(DropdownButtonFormField<String>, 'Reviewer role'),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.text('custom-review').last);
      await tester.pumpAndSettle();
      await tester.tap(find.text('Add required check'));
      await tester.pumpAndSettle();
      await tester.enterText(
        find.widgetWithText(TextField, 'Check ID'),
        'tests',
      );
      await tester.enterText(
        find.widgetWithText(TextField, 'Executable'),
        'check',
      );
      await tester.ensureVisible(find.text('Add argument'));
      await tester.tap(find.text('Add argument'));
      await tester.pumpAndSettle();
      await tester.enterText(
        find.widgetWithText(TextField, 'Argument 1'),
        'line\nbreak',
      );
      await tester.tap(find.text('Add argument'));
      await tester.pumpAndSettle();
      await tester.enterText(
        find.widgetWithText(TextField, 'Time limit in milliseconds'),
        '1000',
      );
      await tester.ensureVisible(find.text('Keep check'));
      await tester.tap(find.text('Keep check'));
      await tester.pumpAndSettle();
      await tester.enterText(
        find.widgetWithText(TextField, 'Maximum automatic repair rounds'),
        '3',
      );
      await tester.ensureVisible(find.text('Save validation settings'));
      await tester.tap(find.text('Save validation settings'));
      await settleHttp(tester);
      expect(submitted, hasLength(1));
      expect(saved, isNull);
      expect(submitted.single['project_id'], 'project-a');
      expect(submitted.single['expected_revision'], '4');
      expect(submitted.single['changes']['validation'], {
        'required_gates': [
          {
            'gate_id': 'tests',
            'argv': ['check', 'line\nbreak', ''],
            'timeout_ms': '1000',
          },
        ],
        'reviewer_role_id': 'custom-review',
        'max_repair_rounds': '3',
      });
      expect(find.text('tests'), findsOneWidget);
      await tester.ensureVisible(find.text('Save validation settings'));
      await tester.tap(find.text('Save validation settings'));
      await settleHttp(tester);
      expect(submitted, hasLength(2));
      expect(submitted[1]['changes'], submitted[0]['changes']);
      expect(saved?.validation?.reviewerRoleId.value, 'custom-review');
      expect(saved?.validationRevision?.toJson(), '5');
      await tester.pumpWidget(const SizedBox());
      client.close();
    },
  );

  testWidgets(
    'authoritative unconfigured and cross-project replacements clear former policy',
    (tester) async {
      final policy = ProjectValidation(
        requiredGates: [
          GateSpec(
            gateId: ActorId('old-tests'),
            argv: ['check', ''],
            timeoutMs: Counter('1'),
          ),
        ],
        reviewerRoleId: ActorId('custom-review'),
      );
      Widget page(ProjectValidation? value) => MaterialApp(
        home: Scaffold(
          body: SingleChildScrollView(
            child: ValidationSettings(
              value: value,
              roles: ConfigurationSnapshot.fromJson(settings('p')).roles,
              onSave: (_) async {},
            ),
          ),
        ),
      );
      await tester.pumpWidget(page(policy));
      await tester.pumpAndSettle();
      expect(find.text('old-tests'), findsOneWidget);
      await tester.pumpWidget(page(null));
      await tester.pumpAndSettle();
      expect(find.text('old-tests'), findsNothing);
      expect(
        find.textContaining('Validation is not configured.'),
        findsOneWidget,
      );
      expect(
        tester
            .widget<FilledButton>(
              find.widgetWithText(FilledButton, 'Save validation settings'),
            )
            .onPressed,
        isNull,
      );
      tester.view.physicalSize = const Size(1200, 4000);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://settings.fixture/')),
        MockClient(
          (_) async =>
              throw StateError('No mutation during project navigation'),
        ),
      );
      Widget project(String id, ProjectValidation? policy) => MaterialApp(
        home: Scaffold(
          body: SettingsPage(
            client: client,
            project: ProjectId(id),
            settings: ConfigurationSnapshot.fromJson({
              ...settings(id),
              'validation': policy?.toJson(),
              'validation_revision': policy == null ? null : '4',
            }),
            onChanged: (_) {},
            reload: () async {},
          ),
        ),
      );
      await tester.pumpWidget(project('project-a', policy));
      await tester.pumpAndSettle();
      expect(find.text('old-tests'), findsOneWidget);
      await tester.pumpWidget(project('project-b', null));
      await tester.pumpAndSettle();
      expect(find.text('old-tests'), findsNothing);
      expect(find.text('Project project-b configuration'), findsOneWidget);
      await tester.pumpWidget(const SizedBox());
      client.close();
    },
  );
  testWidgets(
    'installation editor saves exact operator Git attribution through CAS',
    (tester) async {
      tester.view.physicalSize = const Size(1200, 4000);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      final initial = <String, Object?>{
        ...settings('unused'),
        'project_id': null,
        'git_identity_revision': '2',
        'setup': {
          'git_identity': {
            'name': 'Old Author',
            'email': 'old@example.invalid',
          },
          'lesson_handling': 'project_only',
          'delivery_confirmed': true,
          'publish_branch': false,
          'merge': false,
          'deploy': false,
        },
      };
      final submitted = <Map<String, dynamic>>[];
      ConfigurationSnapshot? saved;
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://settings.fixture/')),
        MockClient((request) async {
          expect(request.method, 'POST');
          final command = jsonDecode(request.body) as Map<String, dynamic>;
          submitted.add(command);
          return http.Response(
            jsonEncode({
              ...initial,
              'revision': '5',
              'git_identity_revision': '5',
              'setup': command['changes']['setup'],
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
              settings: ConfigurationSnapshot.fromJson(initial),
              onChanged: (value) => saved = value,
              reload: () async {},
            ),
          ),
        ),
      );
      await reveal(tester, 'Required Git name');
      await tester.enterText(
        find.widgetWithText(TextField, 'Required Git name'),
        'Selected Author',
      );
      await tester.enterText(
        find.widgetWithText(TextField, 'Required Git email'),
        'selected@example.invalid',
      );
      await reveal(tester, 'Save lesson & delivery choices');
      await tester.tap(find.text('Save lesson & delivery choices'));
      await settleHttp(tester);
      expect(submitted, hasLength(1));
      expect(submitted.single['project_id'], isNull);
      expect(submitted.single['expected_revision'], '4');
      expect(submitted.single['changes']['setup']['git_identity'], {
        'name': 'Selected Author',
        'email': 'selected@example.invalid',
      });
      expect(saved?.setup?.gitIdentity.name, 'Selected Author');
      expect(saved?.gitIdentityRevision?.toJson(), '5');
      await tester.pumpWidget(const SizedBox());
      client.close();
    },
  );
}
