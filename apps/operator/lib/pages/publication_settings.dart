import 'package:flutter/material.dart';
import 'package:ironloom_client/ironloom_client.dart';

import '../widgets.dart';

/// Explicit project publication routing, separate from import provenance and consent.
class PublicationSettings extends StatefulWidget {
  const PublicationSettings({
    super.key,
    required this.value,
    required this.onSave,
  });
  final ProjectPublication? value;
  final Future<void> Function(ProjectPublication) onSave;
  @override
  State<PublicationSettings> createState() => _PublicationSettingsState();
}

class _PublicationSettingsState extends State<PublicationSettings> {
  final repository = TextEditingController();
  final credential = TextEditingController();
  final branch = TextEditingController();
  final base = TextEditingController();
  @override
  void initState() {
    super.initState();
    final target = widget.value?.destination;
    repository.text = target?.repository.value ?? '';
    credential.text = target?.credentialId.value ?? '';
    branch.text = target?.branch.value ?? '';
    base.text = target?.baseBranch.value ?? '';
  }

  @override
  void dispose() {
    repository.dispose();
    credential.dispose();
    branch.dispose();
    base.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => Section(
    'Publication destination',
    children: [
      const Text(
        'Select a GitHub repository, credential reference, publication branch and PR base explicitly. Importing a repository does not grant publication consent. Saving these settings does not publish anything; delivery permission and current access are checked separately.',
      ),
      TextField(
        controller: repository,
        decoration: const InputDecoration(
          labelText: 'Publication repository (owner/repository)',
        ),
      ),
      TextField(
        controller: credential,
        decoration: const InputDecoration(
          labelText: 'Publication credential ID',
        ),
      ),
      TextField(
        controller: branch,
        decoration: const InputDecoration(labelText: 'Publication branch'),
      ),
      TextField(
        controller: base,
        decoration: const InputDecoration(
          labelText: 'Pull request base branch',
        ),
      ),
      AsyncAction(
        label: 'Save publication destination',
        action: () => widget.onSave(
          ProjectPublication(
            destination: PublicationDestination(
              repository: RepositorySlug(repository.text),
              credentialId: CredentialId(credential.text),
              branch: BranchName(branch.text),
              baseBranch: BranchName(base.text),
            ),
          ),
        ),
      ),
      AsyncAction(
        label: 'Clear publication destination',
        action: () => widget.onSave(ProjectPublication(destination: null)),
      ),
    ],
  );
}
