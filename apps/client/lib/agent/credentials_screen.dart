import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../ui/clipboard_copy.dart';
import '../ui/controls.dart';
import '../ui/panels.dart' show MonoTag;
import '../ui/session_status.dart' show StatusPill;
import '../ui/settings/settings_widgets.dart';
import '../ui/states.dart';
import '../ui/surfaces.dart';
import '../ui/tokens.dart';
import '../ui/widgets.dart';
import 'agent_models.dart' show AgentHost;
import 'agent_state.dart' show agentApi;
import 'credentials_api.dart';

List<String> _lines(String text) => [
  for (final l in text.split('\n'))
    if (l.trim().isNotEmpty) l.trim(),
];

List<String> _words(String text) => [
  for (final w in text.split(RegExp(r'[\s,]+')))
    if (w.isNotEmpty) w,
];

/// Settings > Credentials (decision 165-2).
///
/// Values are typed into a sheet, sent in one request and cleared: nothing
/// on this screen or in any provider keeps one, and the list never receives
/// one. The server's 403 decides who sees the page.
class CredentialsScreen extends ConsumerStatefulWidget {
  const CredentialsScreen({super.key});

  @override
  ConsumerState<CredentialsScreen> createState() => _CredentialsScreenState();
}

class _CredentialsScreenState extends ConsumerState<CredentialsScreen> {
  CredentialList? _data;
  List<AgentHost>? _hosts;
  String? _error;
  bool _busy = false;

  CredentialsApi? _api() => ref.read(credentialsApiFactoryProvider)?.call();

  @override
  void initState() {
    super.initState();
    _load();
    _loadHosts();
  }

  Future<void> _load() async {
    if (!mounted) return;
    final api = _api();
    if (api == null) {
      setState(() => _error = 'Sign in first.');
      return;
    }
    try {
      final data = await api.list();
      if (mounted) {
        setState(() {
          _data = data;
          _error = null;
        });
      }
    } catch (e) {
      if (mounted) setState(() => _error = describeFailure(e));
    } finally {
      api.dispose();
    }
    if (!mounted) return;
    ref.invalidate(credentialsSummaryProvider);
  }

  Future<void> _loadHosts() async {
    final api = agentApi(ref);
    if (api == null) return;
    try {
      final hosts = [
        for (final h in await api.hosts())
          if (h.status != 'revoked') h,
      ];
      if (mounted) setState(() => _hosts = hosts);
    } catch (_) {
      if (mounted) setState(() => _hosts = const []);
    } finally {
      api.dispose();
    }
  }

  Map<String, String> get _hostNames => {
    for (final h in _hosts ?? const <AgentHost>[]) h.id: h.name,
  };

  Future<void> _openForm({
    CredentialView? existing,
    required _FormMode mode,
  }) async {
    final done = await showAdaptiveSheet<bool>(
      context: context,
      title: switch (mode) {
        _FormMode.create => 'Add credential',
        _FormMode.edit => 'Edit ${existing!.name}',
        _FormMode.replace => 'Replace value of ${existing!.name}',
      },
      heightFactor: 0.9,
      dialogMaxWidth: 560,
      builder: (_) => _CredentialForm(
        mode: mode,
        existing: existing,
        hosts: _hosts ?? const [],
        api: () => _api(),
      ),
    );
    await _load();
    if (done == true) {
      if (mounted) {
        settingsToast(context, switch (mode) {
          _FormMode.create => 'Saved.',
          _FormMode.edit => 'Updated.',
          _FormMode.replace => 'Value replaced.',
        });
      }
    }
  }

  Future<void> _delete(CredentialView c) async {
    final inSets = c.sets.isEmpty
        ? ''
        : ' It is also removed from ${c.sets.join(', ')}.';
    final ok = await confirmSetting(
      context,
      title: 'Delete ${c.name}?',
      body:
          'Agents lose it right away. Storm cannot revoke it where it came '
          'from.$inSets',
      action: 'Delete',
      confirmKey: const Key('cred-delete-confirm'),
    );
    if (!ok) return;
    await _with((api) => api.delete(c.id));
  }

  Future<void> _copyKey(CredentialView c) async {
    final ok = await copyToClipboard(c.publicKey ?? '');
    if (mounted) {
      settingsToast(
        context,
        ok
            ? 'Public key copied.'
            : 'Could not copy. Select it and copy by hand.',
      );
    }
  }

  Future<void> _with(Future<void> Function(CredentialsApi api) action) async {
    final api = _api();
    if (api == null) return;
    setState(() => _busy = true);
    try {
      await action(api);
      if (!mounted) return;
      await _load();
    } catch (e) {
      if (mounted) settingsToast(context, describeFailure(e));
    } finally {
      api.dispose();
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _openSet(CredentialSetView? existing) async {
    final secrets = [
      for (final c in _data?.credentials ?? const <CredentialView>[])
        if (c.kind == 'secret') c,
    ];
    await showAdaptiveSheet<bool>(
      context: context,
      title: existing == null ? 'New set' : 'Edit ${existing.name}',
      heightFactor: 0.8,
      builder: (_) => _SetForm(
        existing: existing,
        secrets: secrets,
        taken: {
          for (final s in _data?.sets ?? const <CredentialSetView>[]) s.name,
        },
        api: () => _api(),
      ),
    );
    await _load();
  }

  Future<void> _deleteSet(CredentialSetView s) async {
    final ok = await confirmSetting(
      context,
      title: 'Delete the set ${s.name}?',
      body: 'The credentials in it stay; only the grouping goes.',
      action: 'Delete',
      confirmKey: const Key('set-delete-confirm'),
    );
    if (!ok) return;
    await _with((api) => api.deleteSet(s.name));
  }

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final data = _data;
    return SettingsPage(
      title: 'Credentials',
      intro:
          'Keys and tokens your agents can use. Storm keeps them and agents '
          'use them without seeing them.',
      action: StormButton.primary(
        key: const Key('credential-add'),
        label: 'Add credential',
        onPressed: data == null || _busy
            ? null
            : () => _openForm(mode: _FormMode.create),
      ),
      children: [
        const InfoBox(
          'SSH keys and HTTP API credentials never leave this server: agents '
          'sign and call through Storm. A "secret" value is different: agents '
          'on the hosts in its scope can read it. Logins that belong to a CLI '
          '(gh, wrangler, ...) stay with that CLI.',
          key: Key('credentials-note'),
        ),
        if (_error != null)
          SettingsMuted(_error!, danger: true)
        else if (data == null)
          const Padding(
            padding: EdgeInsets.only(top: 16),
            child: SkeletonRows(rows: 3),
          )
        else if (data.credentials.isEmpty)
          Padding(
            padding: EdgeInsets.only(top: t.sp * 2),
            child: const EmptyState(
              key: Key('credentials-empty'),
              icon: Icons.key_outlined,
              title: 'No credentials yet',
              detail:
                  'Add one, for example your homelab SSH key or a Cloudflare '
                  'token.',
            ),
          )
        else ...[
          for (final kind in kCredentialKinds)
            if (data.credentials.any((c) => c.kind == kind)) ...[
              GroupLabel(credentialKindLabel(kind), top: t.sp * 3),
              for (final c in data.credentials)
                if (c.kind == kind)
                  _CredentialTile(
                    credential: c,
                    hostNames: _hostNames,
                    busy: _busy,
                    onEdit: () => _openForm(existing: c, mode: _FormMode.edit),
                    onReplace: () =>
                        _openForm(existing: c, mode: _FormMode.replace),
                    onCopyKey: () => _copyKey(c),
                    onDelete: () => _delete(c),
                  ),
            ],
          ..._sets(data, t),
        ],
      ],
    );
  }

  List<Widget> _sets(CredentialList data, StormTokens t) {
    final hasSecrets = data.credentials.any((c) => c.kind == 'secret');
    return [
      GroupLabel('Sets', top: t.sp * 3),
      const SettingsNote(
        'A set groups secret credentials so a command can take them all at '
        'once.',
      ),
      for (final s in data.sets)
        SettingsItemTile(
          key: Key('set-${s.name}'),
          title: s.name,
          details: [
            SettingsNote(s.members.map((m) => m.name).join(', '), small: true),
          ],
          actions: [
            TextAction(
              key: Key('set-edit-${s.name}'),
              label: 'Edit',
              onTap: _busy ? null : () => _openSet(s),
            ),
            TextAction(
              key: Key('set-delete-${s.name}'),
              label: 'Delete',
              danger: true,
              onTap: _busy ? null : () => _deleteSet(s),
            ),
          ],
        ),
      SettingsButtonRow(
        child: StormButton.outline(
          key: const Key('set-add'),
          label: 'New set',
          onPressed: _busy || !hasSecrets ? null : () => _openSet(null),
        ),
      ),
      if (!hasSecrets)
        const Padding(
          padding: EdgeInsets.only(top: 8),
          child: SettingsNote('Add a secret credential first.', small: true),
        ),
    ];
  }
}

class _CredentialTile extends StatelessWidget {
  const _CredentialTile({
    required this.credential,
    required this.hostNames,
    required this.busy,
    required this.onEdit,
    required this.onReplace,
    required this.onCopyKey,
    required this.onDelete,
  });

  final CredentialView credential;
  final Map<String, String> hostNames;
  final bool busy;
  final VoidCallback onEdit;
  final VoidCallback onReplace;
  final VoidCallback onCopyKey;
  final VoidCallback onDelete;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final c = credential;
    final badges = Wrap(
      spacing: t.sp,
      runSpacing: t.sp * 0.5,
      crossAxisAlignment: WrapCrossAlignment.center,
      children: [
        if (c.env != null) MonoTag(c.env!),
        if (c.createdByAgent)
          MonoTag('Made by an agent', key: Key('cred-agent-${c.id}')),
        if (c.needsValue)
          StatusPill(
            key: Key('cred-status-${c.id}'),
            label: 'Needs a value',
            color: t.danger,
          ),
        if (c.readableByAgents)
          StatusPill(
            key: Key('cred-readable-${c.id}'),
            label: 'Agents can read this',
            color: t.amber,
          ),
      ],
    );
    final facts = [
      c.scope.summary(hostNames),
      if (c.http != null) ...[
        c.http!.baseUrls.join(', '),
        switch (c.http!.attachType) {
          'bearer' => 'Bearer token',
          'basic' => 'Basic auth',
          'header' => 'Header ${c.http!.attachName ?? ''}'.trim(),
          'query' => 'Query ${c.http!.attachName ?? ''}'.trim(),
          final other => other,
        },
        if (c.http!.substitution) '{{cred:${c.name}}} allowed in requests',
      ],
      if (c.ssh != null)
        '${c.ssh!.allowedHosts.length} allowed '
            '${c.ssh!.allowedHosts.length == 1 ? 'host' : 'hosts'}',
      if (c.sets.isNotEmpty) 'In ${c.sets.join(', ')}',
    ];
    return SettingsItemTile(
      key: Key('credential-${c.id}'),
      title: c.name,
      badges: badges,
      details: [
        if (c.description.isNotEmpty) SettingsNote(c.description),
        SettingsNote(facts.join(' · '), small: true),
        if (c.fingerprint != null)
          MonoValue(
            key: Key('cred-fingerprint-${c.id}'),
            c.fingerprint!,
            color: t.text3,
          ),
      ],
      actions: [
        TextAction(
          key: Key('cred-edit-${c.id}'),
          label: 'Edit',
          onTap: busy ? null : onEdit,
        ),
        TextAction(
          key: Key('cred-replace-${c.id}'),
          label: c.kind == 'secret' ? 'Replace or regenerate' : 'Replace',
          accent: c.needsValue,
          onTap: busy ? null : onReplace,
        ),
        if (c.publicKey != null)
          TextAction(
            key: Key('cred-copy-${c.id}'),
            label: 'Copy public key',
            onTap: busy ? null : onCopyKey,
          ),
        TextAction(
          key: Key('cred-delete-${c.id}'),
          label: 'Delete',
          danger: true,
          onTap: busy ? null : onDelete,
        ),
      ],
    );
  }
}

enum _FormMode { create, edit, replace }

final _absolutePath = RegExp(r'^(/|[A-Za-z]:[\\/])');

final _upper = TextInputFormatter.withFunction(
  (old, next) => next.copyWith(text: next.text.toUpperCase()),
);
final _lower = TextInputFormatter.withFunction(
  (old, next) => next.copyWith(text: next.text.toLowerCase()),
);

/// Add, edit or replace one credential. It makes its own request so a
/// refusal shows beside the fields; values are cleared once it is sent.
class _CredentialForm extends StatefulWidget {
  const _CredentialForm({
    required this.mode,
    required this.existing,
    required this.hosts,
    required this.api,
  });

  final _FormMode mode;
  final CredentialView? existing;
  final List<AgentHost> hosts;
  final CredentialsApi? Function() api;

  @override
  State<_CredentialForm> createState() => _CredentialFormState();
}

class _CredentialFormState extends State<_CredentialForm> {
  late String _kind = widget.existing?.kind ?? 'secret';
  late String? _env = widget.existing?.env == 'prod'
      ? null
      : widget.existing?.env;
  late String _scopeKind = widget.existing?.scope.kind ?? 'global';
  String? get _initialEnv =>
      widget.existing?.env == 'prod' ? null : widget.existing?.env;
  late final Set<String> _hostIds = {...?widget.existing?.scope.hosts};

  late final _name = TextEditingController(text: widget.existing?.name);
  late final _description = TextEditingController(
    text: widget.existing?.description,
  );
  late final _workspaces = TextEditingController(
    text: (widget.existing?.scope.workspaces ?? const []).join('\n'),
  );

  bool _generate = false;
  String _charset = 'alnum';
  final _length = TextEditingController(text: '32');
  final _value = MaskedTextController();
  final _sshKey = MaskedTextController();
  final _passphrase = TextEditingController();
  late final _allowedHosts = TextEditingController(
    text: (widget.existing?.ssh?.allowedHosts ?? const []).join('\n'),
  );

  late final _urls = TextEditingController(
    text: (widget.existing?.http?.baseUrls ?? const []).join('\n'),
  );
  late String _attach = widget.existing?.http?.attachType ?? 'bearer';
  String? get _initialAttach => widget.existing?.http?.attachType;
  late final _attachName = TextEditingController(
    text: widget.existing?.http?.attachName,
  );
  final _token = TextEditingController();
  final _username = TextEditingController();
  final _password = TextEditingController();
  late final _methods = TextEditingController(
    text: (widget.existing?.http?.methods ?? const []).join(', '),
  );
  late bool _substitution = widget.existing?.http?.substitution ?? false;
  late final _prefixes = TextEditingController(
    text: (widget.existing?.http?.pathPrefixes ?? const []).join('\n'),
  );

  String? _problem;
  bool _busy = false;

  bool get _create => widget.mode == _FormMode.create;
  bool get _edit => widget.mode == _FormMode.edit;
  bool get _replace => widget.mode == _FormMode.replace;

  @override
  void initState() {
    super.initState();
    _name.addListener(_changed);
  }

  void _changed() => setState(() {});

  @override
  void dispose() {
    for (final c in [_value, _sshKey, _passphrase, _token, _password]) {
      c.clear();
      c.dispose();
    }
    for (final c in [
      _name,
      _description,
      _workspaces,
      _length,
      _allowedHosts,
      _urls,
      _attachName,
      _username,
      _methods,
      _prefixes,
    ]) {
      c.dispose();
    }
    super.dispose();
  }

  String? get _nameProblem {
    final n = _name.text;
    if (n.isEmpty || credentialNamePattern.hasMatch(n)) return null;
    return 'Use capital letters, digits and underscores, starting with a '
        'letter (up to 64).';
  }

  String? _validate() {
    if (_create || _edit) {
      if (!credentialNamePattern.hasMatch(_name.text)) {
        return _name.text.isEmpty ? 'Give it a name.' : _nameProblem;
      }
      if (_scopeKind == 'hosts' && _hostIds.isEmpty) {
        return 'Tick at least one host, or choose Everywhere.';
      }
      if (_scopeKind == 'workspaces') {
        final paths = _lines(_workspaces.text);
        if (paths.isEmpty) return 'Add at least one workspace path.';
        if (paths.any((p) => !_absolutePath.hasMatch(p))) {
          return 'Workspace paths are absolute: start with / or a drive.';
        }
      }
    }
    if (_create || _replace) {
      switch (_kind) {
        case 'secret':
          if (_generate) {
            final n = int.tryParse(_length.text.trim());
            if (n == null || n < 16 || n > 128) {
              return 'The length is between 16 and 128.';
            }
          } else if (_value.text.isEmpty) {
            return 'Enter the value, or generate one.';
          }
        case 'ssh':
          if (_sshKey.text.trim().isEmpty) {
            return 'Paste the private key.';
          }
        case 'http':
          if (_attach == 'basic') {
            if (_username.text.isEmpty || _password.text.isEmpty) {
              return 'Enter the username and password.';
            }
          } else if (_token.text.isEmpty) {
            return 'Enter the token.';
          }
      }
    }
    if (_create || _edit) {
      if (_kind == 'ssh' && _lines(_allowedHosts.text).isEmpty) {
        return 'Add at least one allowed host (a known_hosts line).';
      }
      if (_kind == 'http') {
        final urls = _lines(_urls.text);
        if (urls.isEmpty) return 'Add at least one base URL.';
        if (urls.any((u) => !u.startsWith('http'))) {
          return 'Base URLs start with https://.';
        }
        if ((_attach == 'header' || _attach == 'query') &&
            _attachName.text.trim().isEmpty) {
          return _attach == 'header'
              ? 'Name the header.'
              : 'Name the query parameter.';
        }
      }
    }
    return null;
  }

  static bool _same(Object? a, Object? b) => jsonEncode(a) == jsonEncode(b);

  static bool _sameScope(CredentialScope a, CredentialScope b) =>
      a.kind == b.kind &&
      _same(
        a.hosts.toSet().toList()..sort(),
        b.hosts.toSet().toList()..sort(),
      ) &&
      _same(a.workspaces, b.workspaces);

  CredentialScope get _scope => switch (_scopeKind) {
    'hosts' => CredentialScope.hosts([..._hostIds]..sort()),
    'workspaces' => CredentialScope.workspaces(_lines(_workspaces.text)),
    _ => const CredentialScope.global(),
  };

  SshBinding get _sshBinding =>
      SshBinding(allowedHosts: _lines(_allowedHosts.text));

  HttpBinding get _httpBinding => HttpBinding(
    baseUrls: _lines(_urls.text),
    attachType: _attach,
    attachName: _attach == 'header' || _attach == 'query'
        ? _attachName.text.trim()
        : null,
    methods: [for (final m in _words(_methods.text)) m.toUpperCase()],
    pathPrefixes: _lines(_prefixes.text),
    substitution: _substitution,
  );

  GenerateSpec get _spec =>
      GenerateSpec(length: int.parse(_length.text.trim()), charset: _charset);

  CredentialValue? get _credentialValue => switch (_kind) {
    'secret' => _generate ? null : CredentialValue.text(_value.text),
    'ssh' => CredentialValue.text(_sshKey.text.trim()),
    _ =>
      _attach == 'basic'
          ? CredentialValue.basic(_username.text, _password.text)
          : CredentialValue.text(_token.text),
  };

  void _clearValues() {
    for (final c in [_value, _sshKey, _passphrase, _token, _password]) {
      c.clear();
    }
  }

  Future<void> _submit() async {
    final problem = _validate();
    if (problem != null) {
      setState(() => _problem = problem);
      return;
    }
    final api = widget.api();
    if (api == null) {
      setState(() => _problem = 'Sign in first.');
      return;
    }
    setState(() {
      _busy = true;
      _problem = null;
    });
    try {
      final id = widget.existing?.id;
      if (_create) {
        await api.create(
          name: _name.text,
          kind: _kind,
          scope: _scope,
          description: _description.text.trim(),
          env: _env,
          value: _credentialValue,
          generate: _kind == 'secret' && _generate ? _spec : null,
          passphrase: _kind == 'ssh' ? _passphrase.text : null,
          ssh: _kind == 'ssh' ? _sshBinding : null,
          http: _kind == 'http' ? _httpBinding : null,
        );
      } else if (_edit) {
        final was = widget.existing!;
        final scopeChanged = !_sameScope(was.scope, _scope);
        final sshChanged =
            _kind == 'ssh' && !_same(was.ssh?.toJson(), _sshBinding.toJson());
        final httpChanged =
            _kind == 'http' &&
            !_same(was.http?.toJson(), _httpBinding.toJson());
        final description = _description.text.trim();
        final envChanged = _env != _initialEnv;
        final changed =
            _name.text != was.name ||
            description != was.description ||
            envChanged ||
            scopeChanged ||
            sshChanged ||
            httpChanged;
        if (!changed) {
          if (mounted) Navigator.of(context).pop(false);
          return;
        }
        await api.update(
          id!,
          name: _name.text != was.name ? _name.text : null,
          description: description != was.description ? description : null,
          env: envChanged ? _env : null,
          clearEnv: envChanged && _env == null,
          scope: scopeChanged ? _scope : null,
          ssh: sshChanged ? _sshBinding : null,
          http: httpChanged ? _httpBinding : null,
        );
      } else {
        await api.replaceValue(
          id!,
          value: _credentialValue,
          generate: _kind == 'secret' && _generate ? _spec : null,
          passphrase: _kind == 'ssh' ? _passphrase.text : null,
        );
      }
      _clearValues();
      if (mounted) Navigator.of(context).pop(true);
    } catch (e) {
      if (mounted) setState(() => _problem = describeFailure(e));
    } finally {
      api.dispose();
      if (mounted) setState(() => _busy = false);
    }
  }

  Widget _field(
    String key,
    TextEditingController c,
    String label, {
    String? hint,
    bool obscure = false,
    bool value = false,
    int? lines,
    List<TextInputFormatter>? formatters,
    TextInputType? keyboard,
  }) => Padding(
    padding: EdgeInsets.only(top: context.tokens.sp * 1.5),
    child: StormInput(
      key: Key(key),
      controller: c,
      labelText: label,
      hintText: hint,
      obscureText: obscure,
      autocorrect: false,
      enableSuggestions: !(value || obscure),
      enableIMEPersonalizedLearning: !(value || obscure),
      contextMenuBuilder: value || obscure ? StormInput.withoutCopyOrCut : null,
      minLines: lines,
      maxLines: lines ?? 1,
      inputFormatters: formatters,
      keyboardType:
          keyboard ?? (lines == null ? null : TextInputType.multiline),
      enabled: !_busy,
    ),
  );

  Widget _note(String text, {Key? key}) => Padding(
    padding: EdgeInsets.only(top: context.tokens.sp * 0.75),
    child: SettingsNote(text, key: key, small: true),
  );

  Widget _section(String label) =>
      GroupLabel(label, top: context.tokens.sp * 2.5);

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final metadata = _create || _edit;
    final valueFields = _create || _replace;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        if (_create) ...[
          GroupLabel('Kind', bottom: t.sp),
          ChoiceChips<String>(
            options: [
              for (final k in kCredentialKinds)
                ChoiceOption(
                  k,
                  credentialKindLabel(k),
                  key: Key('cred-kind-$k'),
                ),
            ],
            selected: _kind,
            onSelected: _busy ? null : (k) => setState(() => _kind = k),
          ),
          _note(switch (_kind) {
            'ssh' =>
              'Agents use the key through Storm; it never reaches a host.',
            'http' =>
              'Agents call the API through Storm, which adds the credential.',
            _ => 'Agents on hosts in scope can read this value.',
          }),
        ],
        if (metadata) ...[
          _field(
            'cred-name',
            _name,
            'Name',
            hint: 'CLOUDFLARE_TOKEN',
            formatters: [_upper, LengthLimitingTextInputFormatter(64)],
          ),
          if (_nameProblem != null)
            _note(_nameProblem!, key: const Key('cred-name-problem')),
          _field(
            'cred-description',
            _description,
            'Description (optional)',
            formatters: [LengthLimitingTextInputFormatter(500)],
          ),
          _section('Environment'),
          SizedBox(height: t.sp),
          ChoiceChips<String?>(
            key: const Key('cred-env'),
            options: const [
              ChoiceOption(null, 'None', key: Key('cred-env-none')),
              ChoiceOption('dev', 'Dev', key: Key('cred-env-dev')),
              ChoiceOption('staging', 'Staging', key: Key('cred-env-staging')),
              ChoiceOption(
                'prod',
                'Prod',
                key: Key('cred-env-prod'),
                enabled: false,
              ),
            ],
            selected: _env,
            onSelected: _busy ? null : (e) => setState(() => _env = e),
          ),
          _note(kProdNotAvailable, key: const Key('cred-prod-note')),
          _section('Where it can be used'),
          SizedBox(height: t.sp),
          ChoiceChips<String>(
            key: const Key('cred-scope'),
            options: const [
              ChoiceOption(
                'global',
                'Everywhere',
                key: Key('cred-scope-global'),
              ),
              ChoiceOption('hosts', 'Hosts', key: Key('cred-scope-hosts')),
              ChoiceOption(
                'workspaces',
                'Workspaces',
                key: Key('cred-scope-workspaces'),
              ),
            ],
            selected: _scopeKind,
            onSelected: _busy ? null : (s) => setState(() => _scopeKind = s),
          ),
          if (_scopeKind == 'hosts')
            if (widget.hosts.isEmpty)
              _note('No hosts are enrolled.')
            else
              for (final h in widget.hosts)
                StormCheckboxRow(
                  checkboxKey: Key('cred-host-${h.id}'),
                  value: _hostIds.contains(h.id),
                  onChanged: _busy
                      ? null
                      : (v) => setState(
                          () => v ? _hostIds.add(h.id) : _hostIds.remove(h.id),
                        ),
                  child: Text(h.name),
                ),
          if (_scopeKind == 'workspaces')
            _field(
              'cred-workspaces',
              _workspaces,
              'Workspace paths, one per line',
              hint: '/home/you/project',
              lines: 3,
            ),
        ],
        if (valueFields) ...[
          if (_replace) _section('New value'),
          if (_kind == 'secret') ..._secretFields(),
          if (_kind == 'ssh') ..._sshFields(),
          if (_kind == 'http' && _replace) ..._httpValueFields(),
        ],
        if (metadata && _kind == 'ssh') ..._sshBindingFields(),
        if (metadata && _kind == 'http') ..._httpBindingFields(),
        if (_problem != null) ...[
          SizedBox(height: t.sp),
          SettingsMuted(
            _problem!,
            danger: true,
            key: const Key('cred-problem'),
          ),
        ],
        SettingsButtonRow(
          child: StormButton.primary(
            key: const Key('cred-save'),
            label: _replace ? 'Replace' : 'Save',
            onPressed: _busy ? null : _submit,
          ),
        ),
      ],
    );
  }

  List<Widget> _secretFields() => [
    if (_create) _section('Value'),
    SizedBox(height: context.tokens.sp),
    ChoiceChips<bool>(
      options: const [
        ChoiceOption(false, 'Paste a value', key: Key('cred-mode-paste')),
        ChoiceOption(true, 'Generate one', key: Key('cred-mode-generate')),
      ],
      selected: _generate,
      onSelected: _busy ? null : (g) => setState(() => _generate = g),
    ),
    if (!_generate)
      _field('cred-value', _value, 'Value', value: true, lines: 5)
    else ...[
      _field(
        'cred-length',
        _length,
        'Length (16 to 128)',
        keyboard: TextInputType.number,
        formatters: [FilteringTextInputFormatter.digitsOnly],
      ),
      SizedBox(height: context.tokens.sp),
      ChoiceChips<String>(
        options: [
          for (final c in kGenerateCharsets)
            ChoiceOption(c, c, key: Key('cred-charset-$c')),
        ],
        selected: _charset,
        onSelected: _busy ? null : (c) => setState(() => _charset = c),
      ),
      _note('Storm makes it and keeps it. You will not see it here.'),
    ],
  ];

  List<Widget> _sshFields() => [
    if (_create) _section('Private key'),
    _field(
      'cred-ssh-key',
      _sshKey,
      'OpenSSH private key',
      hint: '-----BEGIN OPENSSH PRIVATE KEY-----',
      value: true,
      lines: 5,
    ),
    _field(
      'cred-passphrase',
      _passphrase,
      'Passphrase (if the key has one)',
      obscure: true,
    ),
    _note(
      'The passphrase is used once to unlock the key; Storm then stores it '
      'sealed, without one.',
    ),
  ];

  List<Widget> _sshBindingFields() => [
    _section('Allowed hosts'),
    _field(
      'cred-allowed-hosts',
      _allowedHosts,
      'known_hosts lines, one per line',
      hint: 'git.example.com ssh-ed25519 AAAA...',
      lines: 3,
    ),
    _note(
      'The key signs only for these servers. Get a line with '
      '`ssh-keyscan host`.',
    ),
  ];

  List<Widget> _httpValueFields() => [
    if (_attach == 'basic') ...[
      _field('cred-username', _username, 'Username'),
      _field('cred-password', _password, 'Password', obscure: true),
    ] else
      _field('cred-token', _token, 'Token', obscure: true),
  ];

  List<Widget> _httpBindingFields() => [
    _section('API'),
    _field(
      'cred-urls',
      _urls,
      'Base URLs, one per line',
      hint: 'https://api.example.com',
      lines: 2,
      keyboard: TextInputType.multiline,
    ),
    SizedBox(height: context.tokens.sp * 1.5),
    ChoiceChips<String>(
      key: const Key('cred-attach'),
      options: [
        for (final (id, label) in const [
          ('bearer', 'Bearer'),
          ('basic', 'Basic'),
          ('header', 'Header'),
          ('query', 'Query'),
        ])
          ChoiceOption(
            id,
            label,
            key: Key('cred-attach-$id'),
            enabled: !_edit || (id == 'basic') == (_initialAttach == 'basic'),
          ),
      ],
      selected: _attach,
      onSelected: _busy ? null : (a) => setState(() => _attach = a),
    ),
    if (_attach == 'header' || _attach == 'query')
      _field(
        'cred-attach-name',
        _attachName,
        _attach == 'header' ? 'Header name' : 'Query parameter',
        hint: _attach == 'header' ? 'X-Api-Key' : 'api_key',
      ),
    if (_create) ..._httpValueFields(),
    _field(
      'cred-methods',
      _methods,
      'Allowed methods (optional)',
      hint: 'GET, POST',
    ),
    _field(
      'cred-prefixes',
      _prefixes,
      'Allowed path prefixes, one per line (optional)',
      hint: '/v1/',
      lines: 2,
    ),
    SettingsRow(
      key: const Key('cred-substitution-row'),
      label: 'Allow {{cred:$_substitutionName}} in request bodies',
      divider: false,
      trailing: StormToggle(
        key: const Key('cred-substitution'),
        value: _substitution,
        onChanged: _busy ? null : (v) => setState(() => _substitution = v),
      ),
    ),
    if (_substitution)
      Padding(
        padding: EdgeInsets.only(top: context.tokens.sp * 0.75),
        child: const InfoBox(
          'An agent can put this credential\'s value into a request it sends '
          'to this credential\'s own base URLs. Only turn this on for '
          'services where that is safe.',
          key: Key('cred-substitution-risk'),
        ),
      ),
  ];

  String get _substitutionName =>
      _name.text.isEmpty ? 'NAME' : _name.text.toUpperCase();
}

/// Create or edit a set of secret credentials.
class _SetForm extends StatefulWidget {
  const _SetForm({
    required this.existing,
    required this.secrets,
    required this.taken,
    required this.api,
  });

  final CredentialSetView? existing;
  final List<CredentialView> secrets;

  /// Names of the sets that exist: saving one is an upsert.
  final Set<String> taken;
  final CredentialsApi? Function() api;

  @override
  State<_SetForm> createState() => _SetFormState();
}

class _SetFormState extends State<_SetForm> {
  late final _name = TextEditingController(text: widget.existing?.name);
  late final Set<String> _ticked = {
    for (final m in widget.existing?.members ?? const <CredentialSetMember>[])
      m.id,
  };
  String? _problem;
  bool _busy = false;

  @override
  void dispose() {
    _name.dispose();
    super.dispose();
  }

  Future<void> _save() async {
    final name = widget.existing?.name ?? _name.text;
    if (!credentialSetNamePattern.hasMatch(name)) {
      setState(
        () => _problem =
            'Use lowercase letters, digits and dashes, starting with a '
            'letter (up to 64).',
      );
      return;
    }
    if (widget.existing == null && widget.taken.contains(name)) {
      setState(() => _problem = 'You already have a set with that name.');
      return;
    }
    if (_ticked.isEmpty) {
      setState(() => _problem = 'Tick at least one credential.');
      return;
    }
    final api = widget.api();
    if (api == null) return;
    setState(() {
      _busy = true;
      _problem = null;
    });
    try {
      await api.putSet(name, [..._ticked]..sort());
      if (mounted) Navigator.of(context).pop(true);
    } catch (e) {
      if (mounted) setState(() => _problem = describeFailure(e));
    } finally {
      api.dispose();
      if (mounted) setState(() => _busy = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        if (widget.existing == null)
          StormInput(
            key: const Key('set-name'),
            controller: _name,
            labelText: 'Set name',
            hintText: 'deploy',
            autocorrect: false,
            inputFormatters: [_lower, LengthLimitingTextInputFormatter(64)],
            enabled: !_busy,
          ),
        GroupLabel('Secrets in it', top: t.sp * 2, bottom: t.sp * 0.5),
        for (final c in widget.secrets)
          StormCheckboxRow(
            checkboxKey: Key('set-member-${c.id}'),
            value: _ticked.contains(c.id),
            onChanged: _busy
                ? null
                : (v) => setState(
                    () => v ? _ticked.add(c.id) : _ticked.remove(c.id),
                  ),
            child: Text(c.name),
          ),
        if (_problem != null)
          SettingsMuted(_problem!, danger: true, key: const Key('set-problem')),
        SettingsButtonRow(
          child: StormButton.primary(
            key: const Key('set-save'),
            label: 'Save',
            onPressed: _busy ? null : _save,
          ),
        ),
      ],
    );
  }
}
