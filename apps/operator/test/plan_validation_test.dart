import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:ironloom_operator/pages/chat_page.dart';

import 'authentication_test.dart' show settleHttp;
import 'validation_settings_test.dart' show settings;

void main() {
  testWidgets(
    'chat displays exact plan policy and historical approval cannot revive after A B A',
    (tester) async {
      tester.view.physicalSize = const Size(1200, 2500);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      final policy = {
        'required_gates': [
          {
            'gate_id': 'tests',
            'argv': ['check', '', 'line\nbreak'],
            'timeout_ms': '1000',
          },
        ],
        'reviewer_role_id': 'custom-review',
        'max_repair_rounds': '2',
      };
      final identity = {
        'name': 'Selected Author',
        'email': 'selected@example.invalid',
      };
      final setup = {
        'git_identity': identity,
        'lesson_handling': 'project_only',
        'delivery_confirmed': true,
        'publish_branch': false,
        'merge': false,
        'deploy': false,
      };
      Map<String, Object?> current = {
        ...settings('p'),
        'setup': setup,
        'git_identity_revision': '2',
        'validation': policy,
        'validation_revision': '3',
      };
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://plan.fixture/')),
        MockClient((request) async {
          if (request.url.path.endsWith('/configuration')) {
            expect(request.url.queryParameters['project_id'], 'p');
            return http.Response(jsonEncode(current), 200);
          }
          if (request.url.path.endsWith('/snapshot')) {
            return http.Response(
              jsonEncode({
                'session': {
                  'conversation_id': 'c',
                  'project_id': 'p',
                  'archived': false,
                  'last_human_interaction_ms': '1',
                },
                'cursor': {'conversation_id': 'c', 'sequence': '0'},
                'revision': '1',
                'active_assignment_id': 'destination-assignment',
                'execution_state': 'waiting_for_human',
                'pause_requested': false,
                'pending_questions': [],
                'plan': {
                  'git_identity': identity,
                  'git_identity_revision': '2',
                  'plan_id': 'plan',
                  'revision': '1',
                  'project_id': 'p',
                  'scope': 'Exact work',
                  'tasks': [
                    {
                      'task_id': 'implement',
                      'role_id': 'custom-implementor',
                      'brief': 'Change only the approved file',
                      'write_files': ['src/change.dart'],
                      'write_directories': [],
                      'depends_on': [],
                    },
                    {
                      'task_id': 'test',
                      'role_id': 'custom-tester',
                      'brief': 'Check the completed implementation',
                      'write_files': [],
                      'write_directories': ['test'],
                      'depends_on': ['implement'],
                    },
                  ],
                  'integration_order': [
                    {
                      'source_assignment': 'source-a',
                      'source_start_revision': 'exact-start-a',
                      'source_plan_id': 'source-plan-a',
                      'source_plan_revision': '2',
                      'source_plan_hash': 'approved-source-hash-a',
                      'task_id': 'implement',
                    },
                    {
                      'source_assignment': 'source-b',
                      'source_start_revision': 'exact-start-b',
                      'source_plan_id': 'source-plan-b',
                      'source_plan_revision': '3',
                      'source_plan_hash': 'approved-source-hash-b',
                      'task_id': 'test',
                    },
                  ],
                  'assumptions': [],
                  'acceptance_criteria': ['Current requirements'],
                  'content_hash': 'service-hash',
                  'model_assignments': [],
                  'allowed_permissions': [],
                  'validation': policy,
                  'validation_revision': '3',
                },
                'approval': {
                  'plan_id': 'plan',
                  'revision': '1',
                  'content_hash': 'service-hash',
                  'approved_by': 'human',
                },
              }),
              200,
            );
          }
          if (request.url.path.endsWith('/history')) {
            return http.Response(
              '{"direction":"backward","as_of":{"conversation_id":"c","sequence":"0"},"items":[]}',
              200,
            );
          }
          if (request.url.path.endsWith('/events')) {
            return http.Response('', 200);
          }
          throw StateError('Unexpected request ${request.url.path}');
        }),
      );
      await tester.pumpWidget(
        MaterialApp(
          home: ChatPage(
            client: client,
            session: AuthenticatedSession(
              operatorId: OperatorId('human'),
              sessionId: ActorId('s'),
              method: LoginMethod.local,
              expiresAtMs: Counter('100'),
            ),
            id: ConversationId('c'),
          ),
        ),
      );
      await settleHttp(tester);
      expect(
        find.text('Task implement · role custom-implementor'),
        findsOneWidget,
      );
      expect(find.text('Task test · role custom-tester'), findsOneWidget);
      expect(find.text('Change only the approved file'), findsOneWidget);
      expect(find.text('Writable files: ["src/change.dart"]'), findsOneWidget);
      expect(find.text('Writable directories: ["test"]'), findsOneWidget);
      expect(find.text('Depends on: ["implement"]'), findsOneWidget);
      expect(
        find.text('Integration destination: destination-assignment'),
        findsOneWidget,
      );
      expect(
        find.text('Integration 1 · source source-a · task implement'),
        findsOneWidget,
      );
      expect(
        find.text('Integration 2 · source source-b · task test'),
        findsOneWidget,
      );
      expect(
        find.text('Source starting revision: exact-start-a'),
        findsOneWidget,
      );
      expect(
        find.text('Source starting revision: exact-start-b'),
        findsOneWidget,
      );
      expect(
        find.text(
          'Source plan: source-plan-a · revision 2 · hash approved-source-hash-a',
        ),
        findsOneWidget,
      );
      expect(
        find.text(
          'Source plan: source-plan-b · revision 3 · hash approved-source-hash-b',
        ),
        findsOneWidget,
      );
      expect(find.text('Reviewer role: custom-review'), findsOneWidget);
      expect(find.text('Maximum automatic repair rounds: 2'), findsOneWidget);
      expect(
        find.text(jsonEncode(['check', '', 'line\nbreak'])),
        findsOneWidget,
      );
      const matches =
          'Recorded approval matches validation settings at the last refresh.';
      const historical =
          'Recorded approval is historical and does not authorize the current validation settings.';
      expect(find.text(matches), findsOneWidget);
      current = {...current, 'revision': '5'};
      await tester.tap(find.byTooltip('Refresh state'));
      await settleHttp(tester);
      expect(
        find.text(matches),
        findsOneWidget,
        reason: 'unrelated revision does not invalidate policy',
      );
      expect(
        find.text(
          'Git author and committer: Selected Author <selected@example.invalid>',
        ),
        findsOneWidget,
      );
      expect(find.text('Git identity revision: 2'), findsOneWidget);
      for (final value in [
        {
          ...setup,
          'git_identity': {
            'name': 'Other Author',
            'email': 'other@example.invalid',
          },
        },
        setup,
      ]) {
        current = {...current, 'setup': value, 'git_identity_revision': '6'};
        await tester.tap(find.byTooltip('Refresh state'));
        await settleHttp(tester);
        expect(
          find.text(historical),
          findsOneWidget,
          reason: 'identity restoration cannot revive the historical revision',
        );
        expect(find.text(matches), findsNothing);
      }
      current = {...current, 'git_identity_revision': '2'};
      current = {
        ...current,
        'revision': '6',
        'validation_revision': '6',
        'validation': {...policy, 'required_gates': []},
      };
      await tester.tap(find.byTooltip('Refresh state'));
      await settleHttp(tester);
      expect(find.text(historical), findsOneWidget);
      expect(find.text(matches), findsNothing);
      current = {
        ...current,
        'revision': '7',
        'validation_revision': '7',
        'validation': policy,
      };
      await tester.tap(find.byTooltip('Refresh state'));
      await settleHttp(tester);
      expect(
        find.text(historical),
        findsOneWidget,
        reason: 'restored values retain a new policy epoch',
      );
      current = {
        ...current,
        'revision': '8',
        'validation_revision': null,
        'validation': null,
      };
      await tester.tap(find.byTooltip('Refresh state'));
      await settleHttp(tester);
      expect(find.text(historical), findsOneWidget);
      await tester.pumpWidget(const SizedBox());
      client.close();
    },
  );
}
