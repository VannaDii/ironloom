import 'package:flutter/material.dart';
import 'package:ironloom_client/ironloom_client.dart';
import 'package:uuid/uuid.dart';

import '../widgets.dart';
import 'instructions.dart';
import 'endpoint_editors.dart';
import 'local_binding_editor.dart';
import 'validation_settings.dart';
import 'publication_settings.dart';
import 'pool_policy_editor.dart';

class SettingsPage extends StatefulWidget {
  const SettingsPage({
    super.key,
    required this.client,
    required this.settings,
    required this.onChanged,
    required this.reload,
    this.project,
  });
  final ProjectId? project;
  final IronloomClient client;
  final ConfigurationSnapshot? settings;
  final ValueChanged<ConfigurationSnapshot> onChanged;
  final Future<void> Function() reload;
  @override
  State<SettingsPage> createState() => _SettingsPageState();
}

class _SettingsPageState extends State<SettingsPage> {
  LessonHandling? handling;
  bool confirmed = false, publish = false, merge = false, deploy = false;
  String? saved;
  final token = TextEditingController();
  final gitName = TextEditingController(), gitEmail = TextEditingController();
  @override
  void initState() {
    super.initState();
    _read();
  }

  @override
  void didUpdateWidget(covariant SettingsPage old) {
    super.didUpdateWidget(old);
    if (old.settings != widget.settings) _read();
  }

  void _read() {
    final setup = widget.settings?.setup;
    gitName.text = setup?.gitIdentity.name ?? '';
    gitEmail.text = setup?.gitIdentity.email ?? '';
    handling = setup?.lessonHandling;
    confirmed = setup?.deliveryConfirmed ?? false;
    publish = setup?.publishBranch ?? false;
    merge = setup?.merge ?? false;
    deploy = setup?.deploy ?? false;
  }

  @override
  void dispose() {
    token.dispose();
    gitName.dispose();
    gitEmail.dispose();
    super.dispose();
  }

  Future<void> save(ConfigurationChange change) async {
    final current = widget.settings;
    if (current == null) throw StateError('Configuration unavailable');
    final value = await widget.client.configure(
      ConfigurationCommand(
        commandId: CommandId(const Uuid().v4()),
        projectId: widget.project,
        expectedRevision: current.revision,
        changes: change,
      ),
    );
    if (!mounted) return;
    widget.onChanged(value);
    if (mounted) setState(() => saved = 'Settings saved.');
  }

  @override
  Widget build(BuildContext context) {
    final settings = widget.settings;
    return PageBody(
      title: widget.project == null
          ? 'Setup & team'
          : 'Project ${widget.project!.value} configuration',
      actions: [
        IconButton(
          onPressed: widget.reload,
          tooltip: 'Refresh configuration',
          icon: const Icon(Icons.refresh),
        ),
      ],
      children: [
        if (saved != null) Notice(saved!),
        if (settings == null)
          const Notice(
            'Configuration is unavailable. Check service access; existing installation identity is retained.',
          ),
        if (widget.project == null)
          Section(
            'Installation access',
            children: [
              const Text(
                'The initial setup token can be redeemed once by an authenticated account. Project access is granted separately.',
              ),
              const SizedBox(height: 12),
              TextField(
                controller: token,
                obscureText: true,
                decoration: const InputDecoration(
                  labelText: 'Initial setup token',
                ),
              ),
              const SizedBox(height: 12),
              AsyncAction(
                label: 'Redeem initial setup token',
                action: () async {
                  final result = await widget.client.bootstrap(
                    BootstrapRedeem(token: SecretInput(token.text)),
                  );
                  token.clear();
                  if (mounted) {
                    setState(
                      () => saved = result.grantsInitialized
                          ? 'Administrator established.'
                          : 'Administrator established; permission initialization is pending.',
                    );
                  }
                  await widget.reload();
                },
              ),
            ],
          ),
        if (widget.project == null)
          Section(
            'Git identity, lessons & delivery',
            children: [
              const Text(
                'Provide the author and committer identity for product Git operations. Imported history keeps its original attribution.',
              ),
              TextField(
                controller: gitName,
                decoration: const InputDecoration(
                  labelText: 'Required Git name',
                ),
              ),
              TextField(
                controller: gitEmail,
                decoration: const InputDecoration(
                  labelText: 'Required Git email',
                ),
              ),
              const Text(
                'Choose how new lessons are shared. Every choice applies lessons immediately in their originating project and assignment.',
              ),
              const SizedBox(height: 16),
              DropdownButtonFormField<LessonHandling>(
                isExpanded: true,
                initialValue: handling,
                decoration: const InputDecoration(
                  labelText: 'Required lesson handling',
                ),
                items: [
                  for (final mode in LessonHandling.values)
                    DropdownMenuItem(
                      value: mode,
                      child: Text(switch (mode) {
                        LessonHandling.shareAcrossProjects =>
                          'Share across projects',
                        LessonHandling.projectOnly => 'Keep within the project',
                        LessonHandling.trackForReview =>
                          'Track for later promotion or pruning',
                      }),
                    ),
                ],
                onChanged: (v) => setState(() => handling = v),
              ),
              CheckboxListTile(
                title: const Text('Publish branches and pull requests'),
                value: publish,
                onChanged: (v) => setState(() => publish = v!),
              ),
              CheckboxListTile(
                title: const Text('Allow protected-branch merges'),
                value: merge,
                onChanged: (v) => setState(() => merge = v!),
              ),
              CheckboxListTile(
                title: const Text('Allow deployments'),
                value: deploy,
                onChanged: (v) => setState(() => deploy = v!),
              ),
              CheckboxListTile(
                title: const Text(
                  'I explicitly confirm these delivery permissions',
                ),
                value: confirmed,
                onChanged: (v) => setState(() => confirmed = v!),
              ),
              AsyncAction(
                label: 'Save lesson & delivery choices',
                action: settings == null || handling == null || !confirmed
                    ? null
                    : () => save(
                        ConfigurationChange(
                          setup: FactorySetup(
                            gitIdentity: GitIdentity(
                              name: gitName.text,
                              email: gitEmail.text,
                            ),
                            lessonHandling: handling!,
                            deliveryConfirmed: confirmed,
                            publishBranch: publish,
                            merge: merge,
                            deploy: deploy,
                          ),
                        ),
                      ),
              ),
            ],
          ),
        if (widget.project == null) ProjectConfiguration(client: widget.client),
        Instructions(client: widget.client, project: widget.project),
        if (widget.project != null && settings != null)
          PublicationSettings(
            key: ValueKey(
              'publication:${widget.project!.value}:${settings.revision}',
            ),
            value: settings.publication,
            onSave: (value) => save(ConfigurationChange(publication: value)),
          ),
        if (widget.project != null && settings != null)
          ValidationSettings(
            key: ValueKey(
              'validation:${widget.project?.value}:${settings.revision}',
            ),
            value: settings.validation,
            roles: settings.roles,
            onSave: (value) => save(ConfigurationChange(validation: value)),
          ),
        Section(
          'Roles',
          children: [
            const Text(
              'Each enabled role needs an explicitly selected model and any applicable reasoning effort.',
            ),
            const SizedBox(height: 12),
            if (settings != null)
              for (final role in settings.roles)
                RoleEditor(
                  key: ValueKey('${role.roleId.value}:${settings.revision}'),
                  role: role,
                  models: settings.models,
                  onRemove: () => save(
                    ConfigurationChange(
                      roles: [
                        for (final current in settings.roles)
                          if (current.roleId.value != role.roleId.value)
                            current,
                      ],
                    ),
                  ),
                  onSave: (updated) => save(
                    ConfigurationChange(
                      roles: [
                        for (final r in settings.roles)
                          r.roleId.value == updated.roleId.value ? updated : r,
                      ],
                    ),
                  ),
                ),
            if (settings != null)
              RoleEditor(
                key: ValueKey('new-role:${settings.revision}'),
                models: settings.models,
                onSave: (role) async {
                  if (settings.roles.any(
                    (existing) => existing.roleId.value == role.roleId.value,
                  )) {
                    throw ValidationErrors([
                      const FieldError('role_id', 'duplicate_role'),
                    ]);
                  }
                  await save(
                    ConfigurationChange(roles: [...settings.roles, role]),
                  );
                },
              ),
          ],
        ),
        Section(
          'Model profiles',
          children: [
            if (settings != null)
              for (final model in settings.models)
                ModelEditor(
                  key: ValueKey(
                    '${model.profileId.value}:${settings.revision}',
                  ),
                  model: model,
                  client: widget.client,
                  project: widget.project,
                  onRemove: () => save(
                    ConfigurationChange(
                      models: [
                        for (final current in settings.models)
                          if (current.profileId.value != model.profileId.value)
                            current,
                      ],
                    ),
                  ),
                  onSave: (updated) => save(
                    ConfigurationChange(
                      models: [
                        for (final m in settings.models)
                          m.profileId.value == updated.profileId.value
                              ? updated
                              : m,
                      ],
                    ),
                  ),
                ),
            if (settings != null)
              ModelEditor(
                key: ValueKey('new-profile:${settings.revision}'),
                client: widget.client,
                project: widget.project,
                onSave: (model) => save(
                  ConfigurationChange(models: [...settings.models, model]),
                ),
              ),
          ],
        ),
        Section(
          'Provider endpoints',
          children: [
            const Text(
              'Protocols, billing and capability declarations are explicit. Secret material is managed separately; changing a credential destination requires management authority.',
            ),
            if (settings != null) ...[
              for (final endpoint in settings.endpoints)
                EndpointEditor(
                  key: ValueKey(
                    'endpoint:${endpoint.provider.value}:${settings.revision}',
                  ),
                  endpoint: endpoint,
                  onSave: (updated) => save(
                    ConfigurationChange(
                      endpoints: [
                        for (final current in settings.endpoints)
                          current.provider.value == updated.provider.value
                              ? updated
                              : current,
                      ],
                    ),
                  ),
                  onRemove: () => save(
                    ConfigurationChange(
                      endpoints: [
                        for (final current in settings.endpoints)
                          if (current.provider.value != endpoint.provider.value)
                            current,
                      ],
                    ),
                  ),
                ),
              EndpointEditor(
                key: ValueKey('new-endpoint:${settings.revision}'),
                onSave: (endpoint) => save(
                  ConfigurationChange(
                    endpoints: [...settings.endpoints, endpoint],
                  ),
                ),
              ),
            ],
          ],
        ),
        Section(
          'Source accounts',
          children: [
            const Text(
              'Choose anonymous access or an authorized credential for each source you use. Saving the list replaces its bindings in this scope.',
            ),
            if (settings != null) ...[
              for (final binding in settings.sourceAccounts)
                SourceAccountEditor(
                  key: ValueKey(
                    'source:${binding.host.value}:${settings.revision}',
                  ),
                  binding: binding,
                  onSave: (updated) => save(
                    ConfigurationChange(
                      sourceAccounts: [
                        for (final current in settings.sourceAccounts)
                          current.host.value == updated.host.value
                              ? updated
                              : current,
                      ],
                    ),
                  ),
                  onRemove: () => save(
                    ConfigurationChange(
                      sourceAccounts: [
                        for (final current in settings.sourceAccounts)
                          if (current.host.value != binding.host.value) current,
                      ],
                    ),
                  ),
                ),
              SourceAccountEditor(
                key: ValueKey('new-source:${settings.revision}'),
                onSave: (binding) => save(
                  ConfigurationChange(
                    sourceAccounts: [...settings.sourceAccounts, binding],
                  ),
                ),
              ),
            ],
          ],
        ),
        Section(
          'Shared physical pool policy',
          children: [
            if (widget.project != null)
              const Text(
                'Installation-wide settings are read-only in a project.',
              ),
            if (settings != null && widget.project != null)
              for (final policy in settings.poolPolicies)
                Text(
                  'Pool ${policy.poolId.value}: headroom ${policy.headroomBytes} bytes; shared concurrency ${policy.concurrency}; observation maximum age ${policy.observationMaxAgeMs} ms',
                ),
            if (settings != null && widget.project == null)
              for (final pool in <String, DeviceId>{
                for (final device in settings.discoveredDevices.where(
                  (device) => device.reconciled && device.parentId == null,
                ))
                  device.deviceId.value: device.deviceId,
                for (final policy in settings.poolPolicies)
                  policy.poolId.value: policy.poolId,
              }.values)
                PoolPolicyEditor(
                  key: ValueKey('pool:${pool.value}:${settings.revision}'),
                  pool: pool,
                  value: settings.poolPolicies
                      .where((policy) => policy.poolId.value == pool.value)
                      .firstOrNull,
                  onSave: (policy) => save(
                    ConfigurationChange(
                      poolPolicies: [
                        ...settings.poolPolicies.where(
                          (current) => current.poolId.value != pool.value,
                        ),
                        ?policy,
                      ],
                    ),
                  ),
                ),
            if (settings?.poolPolicies.isEmpty ?? true)
              const Text(
                'No shared pool policy is saved. No capacity or policy is inferred.',
              ),
          ],
        ),
        Section(
          'Devices',
          children: [
            const Text(
              'Device visibility and enabled choices are separate from backend qualification and capacity admission.',
            ),
            if (settings != null)
              for (final device in settings.discoveredDevices)
                SwitchListTile(
                  title: Text(device.deviceId.value),
                  subtitle: Text(
                    'Host ${device.hostId.value} · ${device.reconciled ? 'Identity reconciled' : 'Identity unresolved; execution blocked'}',
                  ),
                  value: settings.devicePreferences.any(
                    (p) =>
                        p.deviceId.value == device.deviceId.value && p.enabled,
                  ),
                  onChanged: (enabled) => save(
                    ConfigurationChange(
                      devicePreferences: [
                        ...settings.devicePreferences.where(
                          (p) => p.deviceId.value != device.deviceId.value,
                        ),
                        DevicePreference(
                          deviceId: device.deviceId,
                          enabled: enabled,
                        ),
                      ],
                    ),
                  ),
                ),
            if (settings?.discoveredDevices.isEmpty ?? false)
              const Notice(
                'No configured devices are visible. Explicit remote inference does not require a GPU.',
              ),
          ],
        ),
      ],
    );
  }
}

class RoleEditor extends StatefulWidget {
  const RoleEditor({
    super.key,
    this.role,
    this.onRemove,
    required this.models,
    required this.onSave,
  });
  final RoleConfiguration? role;
  final Future<void> Function()? onRemove;
  final List<ModelProfileConfiguration> models;
  final Future<void> Function(RoleConfiguration) onSave;
  @override
  State<RoleEditor> createState() => _RoleEditorState();
}

class _RoleEditorState extends State<RoleEditor> {
  late bool enabled;
  bool? reasoningApplicable;
  late TextEditingController roleId, name;
  ModelProfileId? model;
  late TextEditingController effort, devices, instructions;
  @override
  void initState() {
    super.initState();
    enabled = widget.role?.enabled ?? false;
    reasoningApplicable = widget.role?.reasoningApplicable;
    roleId = TextEditingController(text: widget.role?.roleId.value);
    name = TextEditingController(text: widget.role?.name);
    model = widget.role?.modelProfileId;
    instructions = TextEditingController(
      text: widget.role?.instructionsId.value,
    );
    effort = TextEditingController(text: widget.role?.reasoningEffort?.value);
    devices = TextEditingController(
      text: widget.role?.deviceBindings.map((d) => d.value).join(', '),
    );
  }

  @override
  void dispose() {
    roleId.dispose();
    name.dispose();
    instructions.dispose();
    effort.dispose();
    devices.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => ExpansionTile(
    title: Text(widget.role?.roleId.value ?? 'Add role'),
    subtitle: Text(
      enabled ? (model?.value ?? 'Model selection required') : 'Disabled',
    ),
    children: [
      Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            TextField(
              controller: name,
              decoration: const InputDecoration(labelText: 'Worker name'),
            ),
            const SizedBox(height: 12),
            if (widget.role == null)
              TextField(
                controller: roleId,
                decoration: const InputDecoration(labelText: 'New role ID'),
              ),
            DropdownButtonFormField<bool>(
              initialValue: reasoningApplicable,
              decoration: const InputDecoration(
                labelText: 'Reasoning effort applies to this role',
              ),
              items: const [
                DropdownMenuItem(value: true, child: Text('Yes')),
                DropdownMenuItem(value: false, child: Text('No')),
              ],
              onChanged: (value) => setState(() => reasoningApplicable = value),
            ),
            SwitchListTile(
              title: const Text('Enable role'),
              value: enabled,
              onChanged: (v) => setState(() => enabled = v),
            ),
            DropdownButtonFormField<String>(
              isExpanded: true,
              initialValue:
                  widget.models.any((m) => m.profileId.value == model?.value)
                  ? model?.value
                  : null,
              decoration: const InputDecoration(labelText: 'Model profile'),
              items: [
                for (final m in widget.models)
                  DropdownMenuItem(
                    value: m.profileId.value,
                    child: Text('${m.profileId.value} · ${m.modelId.value}'),
                  ),
              ],
              onChanged: (v) =>
                  setState(() => model = v == null ? null : ModelProfileId(v)),
            ),
            if (reasoningApplicable == true)
              Padding(
                padding: const EdgeInsets.only(top: 12),
                child: TextField(
                  controller: effort,
                  decoration: const InputDecoration(
                    labelText: 'Explicit reasoning effort',
                    helperText:
                        'Choose an effort supported by the selected model.',
                  ),
                ),
              ),
            const SizedBox(height: 12),
            TextField(
              controller: devices,
              decoration: const InputDecoration(
                labelText: 'Optional device bindings',
                helperText: 'Comma-separated configured device IDs',
              ),
            ),
            const SizedBox(height: 12),
            TextField(
              controller: instructions,
              decoration: const InputDecoration(
                labelText: 'Instruction template ID',
                helperText:
                    'Choose an authorized template from the catalog above.',
              ),
            ),
            const SizedBox(height: 12),
            if (widget.onRemove != null)
              AsyncAction(
                label: 'Remove role from team',
                icon: Icons.remove_circle_outline,
                action: widget.onRemove,
              ),
            AsyncAction(
              label: 'Save role',
              action: () => widget.onSave(
                RoleConfiguration(
                  roleId: widget.role?.roleId ?? ActorId(roleId.text.trim()),
                  name: name.text.trim(),
                  enabled: enabled,
                  modelProfileId: model,
                  reasoningApplicable:
                      reasoningApplicable ??
                      (throw ValidationErrors([
                        const FieldError(
                          'reasoning_applicable',
                          'explicit_choice_required',
                        ),
                      ])),
                  reasoningEffort:
                      reasoningApplicable == true &&
                          effort.text.trim().isNotEmpty
                      ? ActorId(effort.text.trim())
                      : null,
                  deviceBindings: [
                    for (final d
                        in devices.text
                            .split(',')
                            .map((v) => v.trim())
                            .where((v) => v.isNotEmpty))
                      DeviceId(d),
                  ],
                  instructionsId: InstructionId(instructions.text.trim()),
                ),
              ),
            ),
          ],
        ),
      ),
    ],
  );
}

class ModelEditor extends StatefulWidget {
  const ModelEditor({
    super.key,
    this.model,
    this.onRemove,
    required this.client,
    this.project,
    required this.onSave,
  });
  final IronloomClient client;
  final ProjectId? project;
  final ModelProfileConfiguration? model;
  final Future<void> Function()? onRemove;
  final Future<void> Function(ModelProfileConfiguration) onSave;
  @override
  State<ModelEditor> createState() => _ModelEditorState();
}

class _ModelEditorState extends State<ModelEditor> {
  final bindingKey = GlobalKey<LocalBindingEditorState>();
  final fields = <String, TextEditingController>{};
  BillingMode? billing;
  bool local = false;
  @override
  void initState() {
    super.initState();
    final m = widget.model;
    final values = {
      'tokens': m?.generationControls.maxOutputTokens.toJson(),
      'duration': m?.generationControls.maxDurationMs.toJson(),
      'repetition': m?.generationControls.repetitionWindow.toJson(),
      'profile': m?.profileId.value,
      'provider': m?.provider.value,
      'model': m?.modelId.value,
      'credential': m?.credentialId?.value,
      'devices': m?.deviceBindings.map((d) => d.value).join(', '),
      'engine': m?.engine?.name.value,
      'version': m?.engine?.version.value,
      'backend': m?.engine?.backend.value,
      'configuration': m?.engine?.configurationHash.value,
    };
    for (final e in values.entries) {
      fields[e.key] = TextEditingController(text: e.value);
    }
    billing = m?.billing;
    local = m?.engine != null;
  }

  @override
  void dispose() {
    for (final c in fields.values) {
      c.dispose();
    }
    super.dispose();
  }

  String value(String key) => fields[key]!.text.trim();
  @override
  Widget build(BuildContext context) => ExpansionTile(
    title: Text(widget.model?.profileId.value ?? 'Add model profile'),
    subtitle: Text(
      widget.model?.modelId.value ??
          'No model or billing mode is selected automatically',
    ),
    children: [
      Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            for (final key in [
              'profile',
              'provider',
              'model',
              'credential',
              'tokens',
              'duration',
              'repetition',
            ])
              Padding(
                padding: const EdgeInsets.only(bottom: 12),
                child: TextField(
                  controller: fields[key],
                  readOnly: key == 'profile' && widget.model != null,
                  decoration: InputDecoration(
                    labelText: switch (key) {
                      'profile' => 'Profile ID',
                      'provider' => 'Provider',
                      'model' => 'Model ID',
                      'tokens' => 'Maximum output tokens',
                      'duration' => 'Maximum generation duration (ms)',
                      'repetition' => 'Repetition monitoring window',
                      _ => 'Credential reference (optional)',
                    },
                  ),
                ),
              ),
            DropdownButtonFormField<BillingMode>(
              isExpanded: true,
              initialValue: billing,
              decoration: const InputDecoration(
                labelText: 'Explicit billing mode',
              ),
              items: [
                for (final b in BillingMode.values)
                  DropdownMenuItem(
                    value: b,
                    child: Text(b.value.replaceAll('_', ' ')),
                  ),
              ],
              onChanged: (v) => setState(() => billing = v),
            ),
            SwitchListTile(
              title: const Text('Local engine profile'),
              value: local,
              onChanged: (v) => setState(() => local = v),
            ),
            if (local)
              for (final key in [
                'engine',
                'version',
                'backend',
                'configuration',
                'devices',
              ])
                Padding(
                  padding: const EdgeInsets.only(bottom: 12),
                  child: TextField(
                    controller: fields[key],
                    decoration: InputDecoration(
                      labelText: switch (key) {
                        'configuration' => 'Engine configuration identity',
                        'devices' => 'Configured device IDs',
                        _ => key,
                      },
                    ),
                  ),
                ),
            if (local)
              LocalBindingEditor(
                key: bindingKey,
                client: widget.client,
                project: widget.project,
                initial: widget.model?.localBinding,
              ),
            if (widget.onRemove != null)
              AsyncAction(
                label: 'Remove model profile',
                icon: Icons.remove_circle_outline,
                action: widget.onRemove,
              ),
            AsyncAction(
              label: 'Save model profile',
              action: billing == null
                  ? null
                  : () => widget.onSave(
                      ModelProfileConfiguration(
                        profileId: ModelProfileId(value('profile')),
                        provider: ActorId(value('provider')),
                        modelId: ActorId(value('model')),
                        generationControls: GenerationControls(
                          maxOutputTokens: Counter(value('tokens')),
                          maxDurationMs: Counter(value('duration')),
                          repetitionWindow: Counter(value('repetition')),
                        ),
                        credentialId: value('credential').isEmpty
                            ? null
                            : CredentialId(value('credential')),
                        billing: billing!,
                        engine: local
                            ? EngineIdentity(
                                name: ActorId(value('engine')),
                                version: ActorId(value('version')),
                                backend: ActorId(value('backend')),
                                configurationHash: ActorId(
                                  value('configuration'),
                                ),
                              )
                            : null,
                        localBinding: local
                            ? bindingKey.currentState?.binding()
                            : null,
                        deviceBindings: local
                            ? [
                                for (final d
                                    in value('devices')
                                        .split(',')
                                        .map((v) => v.trim())
                                        .where((v) => v.isNotEmpty))
                                  DeviceId(d),
                              ]
                            : [],
                      ),
                    ),
            ),
          ],
        ),
      ),
    ],
  );
}

class ProjectConfiguration extends StatefulWidget {
  const ProjectConfiguration({super.key, required this.client});
  final IronloomClient client;
  @override
  State<ProjectConfiguration> createState() => _ProjectConfigurationState();
}

class _ProjectConfigurationState extends State<ProjectConfiguration> {
  final project = TextEditingController();
  ConfigurationSnapshot? settings;
  ProjectId? loadedProject;
  int epoch = 0;
  @override
  void initState() {
    super.initState();
    project.addListener(
      () => setState(() {
        ++epoch;
        settings = null;
        loadedProject = null;
      }),
    );
  }

  @override
  void dispose() {
    project.dispose();
    super.dispose();
  }

  Future<void> load() async {
    final generation = ++epoch;
    final target = ProjectId(project.text.trim());
    final value = await widget.client.configuration(project: target);
    if (mounted && generation == epoch) {
      setState(() {
        settings = value;
        loadedProject = target;
      });
    }
  }

  @override
  Widget build(BuildContext context) {
    final generation = epoch;
    return Section(
      'Project configuration',
      children: [
        const Text(
          'Load a project to edit its effective roles, models and devices. Installation setup remains separate.',
        ),
        TextField(
          controller: project,
          decoration: const InputDecoration(
            labelText: 'Project configuration ID',
          ),
        ),
        AsyncAction(
          key: ValueKey(project.text.trim()),
          label: 'Load project configuration',
          action: load,
        ),
        if (settings != null && loadedProject != null)
          TextButton(
            child: const Text('Edit loaded project configuration'),
            onPressed: () async {
              final target = loadedProject!;
              var current = settings!;
              await showDialog<void>(
                context: context,
                builder: (dialogContext) => Dialog.fullscreen(
                  child: StatefulBuilder(
                    builder: (dialogContext, update) => Column(
                      children: [
                        Align(
                          alignment: Alignment.centerRight,
                          child: IconButton(
                            tooltip: 'Close project configuration',
                            icon: const Icon(Icons.close),
                            onPressed: () => Navigator.pop(dialogContext),
                          ),
                        ),
                        Expanded(
                          child: SettingsPage(
                            client: widget.client,
                            settings: current,
                            project: target,
                            reload: () async {
                              final value = await widget.client.configuration(
                                project: target,
                              );
                              if (dialogContext.mounted) {
                                update(() => current = value);
                              }
                              if (mounted && generation == epoch) {
                                setState(() => settings = value);
                              }
                            },
                            onChanged: (value) {
                              if (dialogContext.mounted) {
                                update(() => current = value);
                              }
                              if (mounted && generation == epoch) {
                                setState(() => settings = value);
                              }
                            },
                          ),
                        ),
                      ],
                    ),
                  ),
                ),
              );
            },
          ),
      ],
    );
  }
}
