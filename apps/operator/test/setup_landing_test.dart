import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:ironloom_operator/app.dart';
import 'package:ironloom_operator/pages/chat_page.dart';
import 'package:ironloom_operator/pages/settings_page.dart';

Map<String, Object?> configured({
  required bool team,
  required List<String> blockers,
}) => {
  'revision': '1',
  'setup': {
    'git_identity': {'name': 'Operator', 'email': 'operator@example.invalid'},
    'lesson_handling': 'project_only',
    'delivery_confirmed': true,
    'publish_branch': true,
    'merge': false,
    'deploy': false,
  },
  'roles': team
      ? [
          {
            'role_id': 'orchestrator',
            'name': 'Configured orchestrator',
            'enabled': true,
            'model_profile_id': 'chosen',
            'reasoning_applicable': false,
            'device_bindings': <Object?>[],
            'instructions_id': 'orchestrator',
          },
        ]
      : <Object?>[],
  'models': team
      ? [
          {
            'profile_id': 'chosen',
            'provider': 'configured',
            'model_id': 'selected',
            'generation_controls': {
              'max_output_tokens': '100',
              'max_duration_ms': '1000',
              'repetition_window': '20',
            },
            'credential_id': 'credential',
            'billing': 'api_key',
            'device_bindings': <Object?>[],
          },
        ]
      : <Object?>[],
  'device_preferences': <Object?>[],
  'endpoints': <Object?>[],
  'source_accounts': <Object?>[],
  'pool_policies': <Object?>[],
  'discovered_devices': <Object?>[],
  'execution_ready': blockers.isEmpty,
  'unmet_prerequisites': blockers,
};

void main() {
  for (final scenario in [
    (
      name: 'saved choices without a team',
      team: false,
      blockers: ['team_configuration_required'],
      setup: true,
    ),
    (
      name: 'saved choices with an unusable selected model',
      team: true,
      blockers: ['role:orchestrator:model_unavailable'],
      setup: true,
    ),
    (name: 'completed choices', team: true, blockers: <String>[], setup: false),
    (
      name: 'completed choices with temporary infrastructure blockers',
      team: true,
      blockers: [
        'workspace_unavailable',
        'sandbox_unavailable',
        'node_enrollment_required',
      ],
      setup: false,
    ),
  ]) {
    testWidgets(
      '${scenario.name} select the resumable landing without locking navigation',
      (tester) async {
        final client = IronloomClient(
          ServerConnection(Uri.parse('https://service/')),
          MockClient((request) async {
            if (request.url.path.endsWith('/configuration')) {
              return http.Response(
                jsonEncode(
                  configured(team: scenario.team, blockers: scenario.blockers),
                ),
                200,
              );
            }
            if (request.url.path.endsWith('/projects')) {
              return http.Response('{"projects":[]}', 200);
            }
            if (request.url.path.endsWith('/sessions')) {
              return http.Response('[]', 200);
            }
            return http.Response('"unavailable"', 503);
          }),
        );
        try {
          await tester.pumpWidget(
            OperatorApp(
              client: client,
              initialSession: AuthenticatedSession(
                operatorId: OperatorId('operator'),
                sessionId: ActorId('session'),
                method: LoginMethod.local,
                expiresAtMs: Counter('100000'),
              ),
            ),
          );
          await tester.runAsync(
            () => Future<void>.delayed(const Duration(milliseconds: 50)),
          );
          await tester.pump(const Duration(milliseconds: 500));
          expect(
            find.byType(scenario.setup ? SettingsPage : DashboardPage),
            findsOneWidget,
          );
          if (scenario.setup) {
            final loaded = tester
                .widget<SettingsPage>(find.byType(SettingsPage))
                .settings!;
            expect(
              loaded.setup,
              isNotNull,
              reason:
                  'saved lesson/delivery choices alone do not complete setup',
            );
          }
          await tester.tap(
            find.text(scenario.setup ? 'Projects' : 'Setup & team').first,
          );
          await tester.runAsync(
            () => Future<void>.delayed(const Duration(milliseconds: 50)),
          );
          await tester.pump(const Duration(milliseconds: 500));
          expect(
            find.byType(scenario.setup ? DashboardPage : SettingsPage),
            findsOneWidget,
          );
        } finally {
          await tester.pumpWidget(const SizedBox());
          client.close();
        }
      },
    );
  }
}
