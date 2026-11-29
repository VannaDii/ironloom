import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:ironloom_operator/pages/access_page.dart';

void main() {
  testWidgets('failed replacement keeps account draft and consent for retry', (
    tester,
  ) async {
    tester.view.physicalSize = const Size(1200, 1800);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    var attempts = 0;
    final requests = <Map<String, dynamic>>[];
    final summary = <String, dynamic>{
      'credential_id': 'selected',
      'owner': 'owner',
      'label': 'Selected fixture',
      'material_kind': 'chatgpt_oauth',
      'revision': '1',
      'permissions': ['replace_credential'],
    };
    final client = IronloomClient(
      ServerConnection(Uri.parse('https://credentials.fixture/')),
      MockClient((request) async {
        if (request.method == 'GET') {
          return http.Response(jsonEncode([summary]), 200);
        }
        requests.add(jsonDecode(request.body) as Map<String, dynamic>);
        attempts++;
        if (attempts == 1) return http.Response('', 503);
        return http.Response(jsonEncode({...summary, 'revision': '2'}), 200);
      }),
    );
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(body: AccessPage(client: client)),
      ),
    );
    await tester.runAsync(
      () => Future<void>.delayed(const Duration(milliseconds: 20)),
    );
    await tester.pump(const Duration(milliseconds: 300));
    expect(find.textContaining('Selected fixture'), findsWidgets);
    await tester.ensureVisible(find.text('Replace credential'));
    await tester.tap(find.text('Replace credential'));
    await tester.pump(const Duration(milliseconds: 300));
    final dialog = find.byType(AlertDialog);
    await tester.tap(
      find.descendant(
        of: dialog,
        matching: find.byType(DropdownButtonFormField<CredentialMaterialKind>),
      ),
    );
    await tester.pump(const Duration(milliseconds: 300));
    await tester.tap(find.text('ChatGPT account for inference').last);
    await tester.pump(const Duration(milliseconds: 300));
    final field = find.descendant(of: dialog, matching: find.byType(TextField));
    await tester.enterText(field, 'protected completed login fixture');
    final consent = find.descendant(
      of: dialog,
      matching: find.byType(CheckboxListTile),
    );
    await tester.tap(consent);
    await tester.pump();
    await tester.ensureVisible(find.text('Use replacement'));
    await tester.tap(find.text('Use replacement'));
    await tester.runAsync(
      () => Future<void>.delayed(const Duration(milliseconds: 20)),
    );
    await tester.pump(const Duration(milliseconds: 300));
    expect(attempts, 1);
    expect(dialog, findsOneWidget);
    expect(
      tester.widget<TextField>(field).controller!.text,
      'protected completed login fixture',
    );
    expect(tester.widget<CheckboxListTile>(consent).value, isTrue);
    await tester.tap(find.text('Use replacement'));
    await tester.runAsync(
      () => Future<void>.delayed(const Duration(milliseconds: 20)),
    );
    await tester.pump(const Duration(milliseconds: 300));
    expect(attempts, 2);
    expect(requests.last['secret'], requests.first['secret']);
    expect(requests.last['secret'], {
      'type': 'chatgpt_oauth',
      'completed_login': 'protected completed login fixture',
      'inference_consent': true,
    });
    for (var i = 0; i < 3; i++) {
      await tester.runAsync(
        () => Future<void>.delayed(const Duration(milliseconds: 20)),
      );
      await tester.pump(const Duration(milliseconds: 300));
    }
    expect(dialog, findsNothing);
    await tester.pumpWidget(const SizedBox());
    client.close();
  });
}
