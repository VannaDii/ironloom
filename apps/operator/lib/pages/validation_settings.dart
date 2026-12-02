import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:ironloom_client/ironloom_client.dart';

import '../widgets.dart';

/// Edits explicit project requirements; no check or reviewer is selected implicitly.
class ValidationSettings extends StatefulWidget {
  const ValidationSettings({
    super.key,
    this.value,
    required this.roles,
    required this.onSave,
  });
  final ProjectValidation? value;
  final List<RoleConfiguration> roles;
  final Future<void> Function(ProjectValidation) onSave;
  @override
  State<ValidationSettings> createState() => _ValidationSettingsState();
}

class _ValidationSettingsState extends State<ValidationSettings> {
  String? reviewer;
  late List<GateSpec> gates;
  late TextEditingController repairs;
  int? editing;
  bool adding = false;
  @override
  void initState() {
    super.initState();
    repairs = TextEditingController(
      text: widget.value?.maxRepairRounds?.toString() ?? '',
    );
    reviewer = widget.value?.reviewerRoleId.value;
    gates = [...?widget.value?.requiredGates];
  }

  @override
  void didUpdateWidget(covariant ValidationSettings oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (!identical(oldWidget.value, widget.value)) {
      repairs.text = widget.value?.maxRepairRounds?.toString() ?? '';
      reviewer = widget.value?.reviewerRoleId.value;
      gates = [...?widget.value?.requiredGates];
      editing = null;
      adding = false;
    }
  }

  @override
  void dispose() {
    repairs.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final roles = widget.roles.where((role) => role.enabled).toList();
    return Section(
      'Project validation',
      children: [
        if (widget.value == null)
          const Notice(
            'Validation is not configured. Select a reviewer and the checks required by this project. Missing settings do not mean no checks.',
          ),
        const Text(
          'Changes here are drafts until Save validation settings succeeds.',
        ),
        const Text(
          'These requirements do not grant merge or delivery permission. Commands must keep source read-only and place generated output in the allowed artifact area.',
        ),
        if (roles.isEmpty)
          const Notice(
            'Enable and configure a reviewer role in Roles before saving validation settings.',
          ),
        DropdownButtonFormField<String>(
          initialValue: roles.any((role) => role.roleId.value == reviewer)
              ? reviewer
              : null,
          decoration: const InputDecoration(labelText: 'Reviewer role'),
          items: [
            for (final role in roles)
              DropdownMenuItem(
                value: role.roleId.value,
                child: Text(role.roleId.value),
              ),
          ],
          onChanged: (value) => setState(() => reviewer = value),
        ),
        TextField(
          controller: repairs,
          decoration: const InputDecoration(
            labelText: 'Maximum automatic repair rounds',
            helperText: 'Leave empty to require a role or operator decision after failed validation.',
          ),
          keyboardType: TextInputType.number,
        ),
        for (var i = 0; i < gates.length; i++)
          Card(
            child: Padding(
              padding: const EdgeInsets.all(12),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(
                    gates[i].gateId.value,
                    style: Theme.of(context).textTheme.titleSmall,
                  ),
                  SelectableText(gates[i].argv.join('\n')),
                  Text('Time limit: ${gates[i].timeoutMs} ms'),
                  Wrap(
                    children: [
                      TextButton(
                        onPressed: () => setState(() {
                          editing = i;
                          adding = false;
                        }),
                        child: Text('Edit ${gates[i].gateId.value}'),
                      ),
                      TextButton(
                        onPressed: () => setState(() {
                          gates.removeAt(i);
                          editing = null;
                          adding = false;
                        }),
                        child: Text('Remove ${gates[i].gateId.value}'),
                      ),
                    ],
                  ),
                ],
              ),
            ),
          ),
        if (gates.isEmpty)
          const Text(
            'No checks selected. Save this only if the project requires no configured checks; repository requirements still apply.',
          ),
        TextButton(
          onPressed: () => setState(() {
            editing = null;
            adding = true;
          }),
          child: const Text('Add required check'),
        ),
        if (adding || editing != null)
          _GateEditor(
            key: ValueKey(adding ? 'new' : editing),
            value: editing == null ? null : gates[editing!],
            onSave: (gate) {
              if (gates.asMap().entries.any(
                (entry) =>
                    entry.key != editing &&
                    entry.value.gateId.value == gate.gateId.value,
              )) {
                throw ValidationErrors([
                  const FieldError('gate_id', 'duplicate_gate'),
                ]);
              }
              setState(() {
                if (editing case final index?) {
                  gates[index] = gate;
                } else {
                  gates.add(gate);
                }
                editing = null;
                adding = false;
              });
            },
          ),
        AsyncAction(
          label: 'Save validation settings',
          action:
              reviewer == null ||
                  !roles.any((role) => role.roleId.value == reviewer) ||
                  adding ||
                  editing != null
              ? null
              : () async {
                  await widget.onSave(
                    ProjectValidation(
                      maxRepairRounds: repairs.text.trim().isEmpty
                          ? null
                          : Counter.fromJson(repairs.text.trim()),
                      requiredGates: gates,
                      reviewerRoleId: ActorId(reviewer!),
                    ),
                  );
                },
        ),
      ],
    );
  }
}

class _GateEditor extends StatefulWidget {
  const _GateEditor({super.key, this.value, required this.onSave});
  final GateSpec? value;
  final void Function(GateSpec) onSave;
  @override
  State<_GateEditor> createState() => _GateEditorState();
}

class _GateEditorState extends State<_GateEditor> {
  final id = TextEditingController(),
      program = TextEditingController(),
      lifetime = TextEditingController();
  final arguments = <TextEditingController>[];
  @override
  void initState() {
    super.initState();
    final gate = widget.value;
    if (gate != null) {
      id.text = gate.gateId.value;
      program.text = gate.argv.first;
      arguments.addAll(
        gate.argv.skip(1).map((value) => TextEditingController(text: value)),
      );
      lifetime.text = gate.timeoutMs.toString();
    }
  }

  @override
  void dispose() {
    for (final field in [id, program, ...arguments, lifetime]) {
      field.dispose();
    }
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => Column(
    children: [
      TextField(
        controller: id,
        decoration: const InputDecoration(labelText: 'Check ID'),
      ),
      TextField(
        controller: program,
        decoration: const InputDecoration(labelText: 'Executable'),
      ),
      for (var i = 0; i < arguments.length; i++)
        Row(
          children: [
            Expanded(
              child: TextField(
                controller: arguments[i],
                maxLines: null,
                decoration: InputDecoration(labelText: 'Argument ${i + 1}'),
              ),
            ),
            IconButton(
              tooltip: 'Remove argument ${i + 1}',
              icon: const Icon(Icons.remove_circle_outline),
              onPressed: () => setState(() => arguments.removeAt(i).dispose()),
            ),
          ],
        ),
      TextButton(
        onPressed: () => setState(() => arguments.add(TextEditingController())),
        child: const Text('Add argument'),
      ),
      const Text(
        'Each argument is passed exactly, including empty text. No shell is added.',
      ),
      TextField(
        controller: lifetime,
        keyboardType: TextInputType.number,
        decoration: const InputDecoration(
          labelText: 'Time limit in milliseconds',
        ),
      ),
      AsyncAction(
        label: 'Keep check',
        action: () async {
          widget.onSave(
            GateSpec(
              gateId: ActorId(id.text),
              argv: [program.text, ...arguments.map((field) => field.text)],
              timeoutMs: Counter(lifetime.text),
            ),
          );
        },
      ),
    ],
  );
}

/// Compares only the current authoritative policy snapshot, never conferring execution authority.
bool matchesPlanValidation(PlanRevision plan, ConfigurationSnapshot? current) =>
    plan.gitIdentity != null &&
    plan.gitIdentityRevision != null &&
    current?.gitIdentityRevision?.compareTo(plan.gitIdentityRevision!) == 0 &&
    jsonEncode(current?.setup?.gitIdentity.toJson()) ==
        jsonEncode(plan.gitIdentity!.toJson()) &&
    plan.validation != null &&
    plan.validationRevision != null &&
    current != null &&
    current.projectId?.value == plan.projectId.value &&
    current.validationRevision?.compareTo(plan.validationRevision!) == 0 &&
    current.validation != null &&
    jsonEncode(current.validation!.toJson()) ==
        jsonEncode(plan.validation!.toJson());

/// Displays the exact material requirements included in the human-approved plan hash.
class PlanValidationSummary extends StatelessWidget {
  const PlanValidationSummary({super.key, required this.plan});
  final PlanRevision plan;
  @override
  Widget build(BuildContext context) {
    final policy = plan.validation;
    if (policy == null) {
      return const Notice(
        'Project validation is unknown. This plan cannot authorize implementation until requirements are configured and a new bound plan is approved.',
      );
    }
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text('Validation settings revision ${plan.validationRevision}'),
        Text(
          plan.gitIdentity == null
              ? 'Git identity: unknown; execution approval unavailable'
              : 'Git author and committer: ${plan.gitIdentity!.name} <${plan.gitIdentity!.email}>',
        ),
        Text('Git identity revision: ${plan.gitIdentityRevision ?? "unknown"}'),
        Text('Reviewer role: ${policy.reviewerRoleId.value}'),
        Text(
          policy.maxRepairRounds == null
              ? 'Automatic repair: disabled'
              : 'Maximum automatic repair rounds: ${policy.maxRepairRounds}',
        ),
        if (policy.requiredGates.isEmpty)
          const Text(
            'Explicitly configured checks: none. Repository requirements still apply.',
          ),
        for (final gate in policy.requiredGates) ...[
          Text('Required check: ${gate.gateId.value} · ${gate.timeoutMs} ms'),
          SelectableText(jsonEncode(gate.argv)),
        ],
      ],
    );
  }
}
