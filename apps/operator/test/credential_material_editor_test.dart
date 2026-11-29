import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:ironloom_operator/pages/credential_material_editor.dart';

Future<void> select(WidgetTester tester, String choice) async {
  await tester.tap(
    find.byType(DropdownButtonFormField<CredentialMaterialKind>),
  );
  await tester.pumpAndSettle();
  await tester.tap(find.text(choice).last);
  await tester.pumpAndSettle();
}

FilledButton saveButton(WidgetTester tester) =>
    tester.widget(find.byType(FilledButton));

void main() {
  testWidgets(
    'token submission requires explicit type and never sniffs account JSON',
    (tester) async {
      final saved = <CredentialMaterialInput>[];
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: SingleChildScrollView(
              child: CredentialMaterialEditor(
                actionLabel: 'Save fixture',
                onSave: (value) async {
                  saved.add(value);
                },
              ),
            ),
          ),
        ),
      );
      expect(saveButton(tester).onPressed, isNull);
      await select(tester, 'API key or source token');
      const text = '{"auth_mode":"chatgpt","tokens":"inert"}';
      await tester.enterText(find.byType(TextField), text);
      await tester.pump();
      await tester.tap(find.text('Save fixture'));
      await tester.pumpAndSettle();
      expect(saved.single.toJson(), {'type': 'token', 'value': text});
      expect(
        tester.widget<TextField>(find.byType(TextField)).controller!.text,
        isEmpty,
      );
    },
  );
  testWidgets(
    'account save requires consent and switching type discards protected draft',
    (tester) async {
      final saved = <CredentialMaterialInput>[];
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: SingleChildScrollView(
              child: CredentialMaterialEditor(
                actionLabel: 'Save fixture',
                onSave: (value) async {
                  saved.add(value);
                },
              ),
            ),
          ),
        ),
      );
      await select(tester, 'ChatGPT account for inference');
      await tester.enterText(
        find.byType(TextField),
        'protected completed login',
      );
      await tester.pump();
      expect(saveButton(tester).onPressed, isNull);
      await tester.tap(find.byType(CheckboxListTile));
      await tester.pump();
      await tester.tap(find.text('Save fixture'));
      await tester.pumpAndSettle();
      expect(saved.single.toJson(), {
        'type': 'chatgpt_oauth',
        'completed_login': 'protected completed login',
        'inference_consent': true,
      });
      expect(
        tester.widget<CheckboxListTile>(find.byType(CheckboxListTile)).value,
        isFalse,
      );
      await tester.enterText(find.byType(TextField), 'another protected draft');
      await tester.tap(find.byType(CheckboxListTile));
      await select(tester, 'API key or source token');
      expect(
        tester.widget<TextField>(find.byType(TextField)).controller!.text,
        isEmpty,
      );
      expect(saveButton(tester).onPressed, isNull);
      await select(tester, 'ChatGPT account for inference');
      expect(
        tester.widget<CheckboxListTile>(find.byType(CheckboxListTile)).value,
        isFalse,
      );
      expect(saved, hasLength(1));
    },
  );
  testWidgets(
    'failed account submission retains consent and protected draft without exposing error text',
    (tester) async {
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: SingleChildScrollView(
              child: CredentialMaterialEditor(
                actionLabel: 'Save fixture',
                onSave: (_) async {
                  throw StateError('private-error-material');
                },
              ),
            ),
          ),
        ),
      );
      await select(tester, 'ChatGPT account for inference');
      await tester.enterText(find.byType(TextField), 'protected draft');
      await tester.tap(find.byType(CheckboxListTile));
      await tester.pump();
      await tester.tap(find.text('Save fixture'));
      await tester.pumpAndSettle();
      expect(
        tester.widget<TextField>(find.byType(TextField)).controller!.text,
        'protected draft',
      );
      expect(
        tester.widget<CheckboxListTile>(find.byType(CheckboxListTile)).value,
        isTrue,
      );
      expect(find.textContaining('private-error-material'), findsNothing);
      expect(saveButton(tester).onPressed, isNotNull);
    },
  );
}
