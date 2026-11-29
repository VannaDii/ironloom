import 'package:flutter/material.dart';
import 'package:ironloom_client/ironloom_client.dart';

import '../widgets.dart';

/// Explicit protected-material choice shared by creation and replacement.
class CredentialMaterialEditor extends StatefulWidget {
  const CredentialMaterialEditor({
    super.key,
    required this.actionLabel,
    required this.onSave,
  });
  final String actionLabel;
  final Future<void> Function(CredentialMaterialInput) onSave;
  @override
  State<CredentialMaterialEditor> createState() =>
      _CredentialMaterialEditorState();
}

class _CredentialMaterialEditorState extends State<CredentialMaterialEditor> {
  final material = TextEditingController();
  CredentialMaterialKind? kind;
  bool consent = false, busy = false;
  @override
  void dispose() {
    material.clear();
    material.dispose();
    super.dispose();
  }

  Future<void> save() async {
    final selected = kind!;
    final value = selected == CredentialMaterialKind.token
        ? CredentialMaterialInput.token(SecretInput(material.text))
        : CredentialMaterialInput.chatgptOauth(
            SecretInput(material.text),
            inferenceConsent: consent,
          );
    setState(() => busy = true);
    try {
      await widget.onSave(value);
      if (mounted) {
        material.clear();
        setState(() => consent = false);
      }
    } finally {
      if (mounted) setState(() => busy = false);
    }
  }

  @override
  Widget build(BuildContext context) => Column(
    crossAxisAlignment: CrossAxisAlignment.stretch,
    children: [
      DropdownButtonFormField<CredentialMaterialKind>(
        initialValue: kind,
        decoration: const InputDecoration(labelText: 'Credential type'),
        items: const [
          DropdownMenuItem(
            value: CredentialMaterialKind.token,
            child: Text('API key or source token'),
          ),
          DropdownMenuItem(
            value: CredentialMaterialKind.chatgptOauth,
            child: Text('ChatGPT account for inference'),
          ),
        ],
        onChanged: busy
            ? null
            : (value) {
                material.clear();
                setState(() {
                  kind = value;
                  consent = false;
                });
              },
      ),
      const SizedBox(height: 12),
      if (kind == CredentialMaterialKind.chatgptOauth) ...[
        const Text(
          'Complete the supported account sign-in locally, then paste the protected completed-login record here. The service checks its account and login provenance. Native control enrollment remains separate.',
        ),
        const SizedBox(height: 12),
      ],
      TextField(
        controller: material,
        enabled: kind != null && !busy,
        obscureText: true,
        enableSuggestions: false,
        autocorrect: false,
        decoration: InputDecoration(
          labelText: kind == CredentialMaterialKind.chatgptOauth
              ? 'Protected completed-login record'
              : 'API key or source token',
        ),
        onChanged: (_) => setState(() {}),
      ),
      if (kind == CredentialMaterialKind.chatgptOauth)
        CheckboxListTile(
          value: consent,
          onChanged: busy
              ? null
              : (value) => setState(() => consent = value ?? false),
          title: const Text('Allow eligible model requests using this account'),
          subtitle: const Text(
            'Account billing stays selected. This does not authorize API-key billing or grant project access.',
          ),
          controlAffinity: ListTileControlAffinity.leading,
          contentPadding: EdgeInsets.zero,
        ),
      const SizedBox(height: 12),
      AsyncAction(
        label: widget.actionLabel,
        action:
            busy ||
                kind == null ||
                material.text.trim().isEmpty ||
                (kind == CredentialMaterialKind.chatgptOauth && !consent)
            ? null
            : save,
      ),
    ],
  );
}
