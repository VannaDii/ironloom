import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:ironloom_operator/pages/access_page.dart';

void main() {
  testWidgets(
    'explicit provisioned enrollment preserves denied input and sends no fabricated identity',
    (tester) async {
      tester.view.physicalSize = const Size(1200, 1800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      final requests = <Map<String, Object?>>[];
      final client = IronloomClient(
        ServerConnection(Uri.parse('https://service/')),
        MockClient((request) async {
          if (request.method == 'GET') return http.Response('[]', 200);
          expect(request.url.path, '/api/v1/nodes');
          final body = jsonDecode(request.body) as Map<String, Object?>;
          requests.add(body);
          if (requests.length == 1) return http.Response('"forbidden"', 403);
          return http.Response(
            jsonEncode({
              'installation_id': 'actual-installation',
              'node_id': body['node_id'],
              'host_id': body['host_id'],
              'approved_by': 'authenticated-admin',
              'public_key': body['public_key'],
              'key_access_ref': body['key_access_ref'],
              'protocol_revision': body['protocol_revision'],
            }),
            200,
          );
        }),
      );
      try {
        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(body: AccessPage(client: client)),
          ),
        );
        await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 20)),
        );
        await tester.pump();
        for (final entry in {
          'Configured service node ID': 'configured-node',
          'Provisioned physical host ID': 'physical-host',
          'Provisioned node public key': 'provisioned-key',
          'Wrapped-key access reference': 'key-reference',
          'Installation protocol revision': '1',
        }.entries) {
          final field = find.widgetWithText(TextField, entry.key);
          await tester.ensureVisible(field);
          expect(tester.widget<TextField>(field).controller!.text, isEmpty);
          await tester.enterText(field, entry.value);
        }
        Future<void> submit() async {
          await tester.ensureVisible(find.text('Enroll this service node'));
          await tester.tap(find.text('Enroll this service node'));
          await tester.runAsync(
            () => Future<void>.delayed(const Duration(milliseconds: 20)),
          );
          await tester.pump(const Duration(milliseconds: 300));
        }

        await submit();
        expect(requests, hasLength(1));
        expect(
          find.text('You do not have permission for this action.'),
          findsOneWidget,
        );
        expect(
          tester
              .widget<TextField>(
                find.widgetWithText(TextField, 'Provisioned node public key'),
              )
              .controller!
              .text,
          'provisioned-key',
        );
        await submit();
        expect(requests, hasLength(2));
        expect(
          requests.last.keys,
          unorderedEquals([
            'command_id',
            'node_id',
            'host_id',
            'public_key',
            'key_access_ref',
            'protocol_revision',
          ]),
        );
        expect(
          {...requests.first}..remove('command_id'),
          {...requests.last}..remove('command_id'),
        );
        expect(
          find.text('Enrolled configured-node on physical-host'),
          findsOneWidget,
        );
      } finally {
        await tester.pumpWidget(const SizedBox());
        client.close();
      }
    },
  );
}
