/// Credential manager, client side (decision 165). Values go up once in a
/// request body and never come back: no view type here holds one.
library;

import 'dart:async';
import 'dart:convert';

import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:http/http.dart' as http;

import '../api/models.dart';
import '../state/app_state.dart' show sessionClientProvider;
import 'agent_state.dart' show agentRefreshInterval, sessionCredentialsProvider;

final credentialNamePattern = RegExp(r'^[A-Z][A-Z0-9_]{0,63}$');
final credentialSetNamePattern = RegExp(r'^[a-z][a-z0-9-]{0,63}$');

const kCredentialKinds = ['secret', 'ssh', 'http'];
const kCredentialEnvs = ['dev', 'staging', 'prod'];
const kGenerateCharsets = ['alnum', 'hex', 'base64url'];
const kProdNotAvailable = 'Prod credentials come with approvals — not yet';

String credentialKindLabel(String kind) => switch (kind) {
  'secret' => 'Secret',
  'ssh' => 'SSH key',
  'http' => 'HTTP API',
  _ => kind,
};

/// Where a credential may be used.
class CredentialScope {
  const CredentialScope.global()
    : kind = 'global',
      hosts = const [],
      workspaces = const [];
  const CredentialScope.hosts(this.hosts)
    : kind = 'hosts',
      workspaces = const [];
  const CredentialScope.workspaces(this.workspaces)
    : kind = 'workspaces',
      hosts = const [];

  /// `global`, `hosts` or `workspaces`.
  final String kind;
  final List<String> hosts;
  final List<String> workspaces;

  factory CredentialScope.fromJson(Map<String, dynamic> j) =>
      switch (j['kind']) {
        'hosts' => CredentialScope.hosts([
          for (final h in j['hosts'] as List? ?? const []) '$h',
        ]),
        'workspaces' => CredentialScope.workspaces([
          for (final w in j['workspaces'] as List? ?? const []) '$w',
        ]),
        _ => const CredentialScope.global(),
      };

  Map<String, Object> toJson() => switch (kind) {
    'hosts' => {'kind': 'hosts', 'hosts': hosts},
    'workspaces' => {'kind': 'workspaces', 'workspaces': workspaces},
    _ => {'kind': 'global'},
  };

  /// A few words; [hostNames] maps host ids to names.
  String summary(Map<String, String> hostNames) => switch (kind) {
    'hosts' =>
      hosts.length == 1
          ? 'Host: ${hostNames[hosts.single] ?? '1 host'}'
          : '${hosts.length} hosts',
    'workspaces' =>
      workspaces.length == 1
          ? 'Workspace: ${workspaces.single}'
          : '${workspaces.length} workspaces',
    _ => 'Everywhere',
  };
}

class SshBinding {
  const SshBinding({required this.allowedHosts});

  final List<String> allowedHosts;

  factory SshBinding.fromJson(Map<String, dynamic> j) => SshBinding(
    allowedHosts: [
      for (final h in j['allowed_hosts'] as List? ?? const []) '$h',
    ],
  );

  Map<String, Object> toJson() => {'allowed_hosts': allowedHosts};
}

class HttpBinding {
  const HttpBinding({
    required this.baseUrls,
    required this.attachType,
    this.attachName,
    this.methods = const [],
    this.pathPrefixes = const [],
    this.substitution = false,
  });

  final List<String> baseUrls;

  /// `bearer`, `basic`, `header` or `query`.
  final String attachType;
  final String? attachName;
  final List<String> methods;
  final List<String> pathPrefixes;

  /// Lets `{{cred:NAME}}` in a request stand for this credential, towards its
  /// own base URLs only.
  final bool substitution;

  factory HttpBinding.fromJson(Map<String, dynamic> j) {
    final attach = (j['attach'] as Map?) ?? const {};
    final rules = (j['rules'] as Map?) ?? const {};
    return HttpBinding(
      baseUrls: [for (final u in j['base_urls'] as List? ?? const []) '$u'],
      attachType: '${attach['type'] ?? 'bearer'}',
      attachName: attach['name'] as String?,
      methods: [for (final m in rules['methods'] as List? ?? const []) '$m'],
      pathPrefixes: [
        for (final p in rules['path_prefixes'] as List? ?? const []) '$p',
      ],
      substitution: j['substitution'] == true,
    );
  }

  Map<String, Object> toJson() => {
    'base_urls': baseUrls,
    'attach': {
      'type': attachType,
      if (attachName != null && attachName!.isNotEmpty) 'name': attachName!,
    },
    if (methods.isNotEmpty || pathPrefixes.isNotEmpty)
      'rules': {
        if (methods.isNotEmpty) 'methods': methods,
        if (pathPrefixes.isNotEmpty) 'path_prefixes': pathPrefixes,
      },
    if (substitution) 'substitution': true,
  };
}

/// One credential as the owner sees it. **Never a value**: a fingerprint at
/// most.
class CredentialView {
  const CredentialView({
    required this.id,
    required this.name,
    required this.kind,
    required this.description,
    required this.env,
    required this.scope,
    required this.fingerprint,
    required this.status,
    required this.publicKey,
    required this.ssh,
    required this.http,
    required this.readableByAgents,
    required this.sets,
    this.createdByAgent = false,
  });

  final String id;
  final String name;
  final String kind;
  final String description;
  final String? env;
  final CredentialScope scope;
  final String? fingerprint;

  /// `active`, or `needs_value` when the server's key is gone.
  final String status;
  final String? publicKey;
  final SshBinding? ssh;
  final HttpBinding? http;
  final bool readableByAgents;
  final List<String> sets;

  /// Made by an agent session rather than by the owner here.
  final bool createdByAgent;

  bool get needsValue => status == 'needs_value';

  factory CredentialView.fromJson(Map<String, dynamic> j) {
    final kind = j['kind'] as String;
    return CredentialView(
      id: j['id'] as String,
      name: j['name'] as String,
      kind: kind,
      description: j['description'] as String? ?? '',
      env: j['env'] as String?,
      scope: j['scope'] is Map
          ? CredentialScope.fromJson(
              Map<String, dynamic>.from(j['scope'] as Map),
            )
          : const CredentialScope.global(),
      fingerprint: j['fingerprint'] as String?,
      status: j['status'] as String? ?? 'active',
      publicKey: j['public_key'] as String?,
      ssh: j['ssh'] is Map
          ? SshBinding.fromJson(Map<String, dynamic>.from(j['ssh'] as Map))
          : null,
      http: j['http'] is Map
          ? HttpBinding.fromJson(Map<String, dynamic>.from(j['http'] as Map))
          : null,
      readableByAgents: j['readable_by_agents'] as bool? ?? kind == 'secret',
      sets: [for (final s in j['sets'] as List? ?? const []) '$s'],
      createdByAgent: j['created_by'] is Map,
    );
  }
}

class CredentialSetMember {
  const CredentialSetMember({required this.id, required this.name});

  final String id;
  final String name;
}

class CredentialSetView {
  const CredentialSetView({required this.name, required this.members});

  final String name;
  final List<CredentialSetMember> members;

  factory CredentialSetView.fromJson(Map<String, dynamic> j) =>
      CredentialSetView(
        name: j['name'] as String,
        members: [
          for (final m in j['members'] as List? ?? const [])
            CredentialSetMember(
              id: (m as Map)['id'] as String,
              name: m['name'] as String,
            ),
        ],
      );
}

class CredentialList {
  const CredentialList({required this.credentials, required this.sets});

  final List<CredentialView> credentials;
  final List<CredentialSetView> sets;

  bool get needsAttention => credentials.any((c) => c.needsValue);
}

/// How to make a secret on the server instead of pasting one.
class GenerateSpec {
  const GenerateSpec({this.length = 32, this.charset = 'alnum'});

  final int length;
  final String charset;

  Map<String, Object> toJson() => {'length': length, 'charset': charset};
}

/// A value on its way to the server: held for the length of one submit. Its
/// text never appears in `toString`.
class CredentialValue {
  const CredentialValue.text(String text) : _json = text;
  CredentialValue.basic(String username, String password)
    : _json = {'username': username, 'password': password};

  final Object _json;

  Object toJson() => _json;

  @override
  String toString() => 'CredentialValue(<redacted>)';
}

/// A refusal from `/v1/credentials`, with its stable code.
class CredentialRefusal extends StormApiException {
  CredentialRefusal(super.statusCode, super.message, this.code);

  final String? code;
}

String describeCredentialError(
  String? code,
  int status, {
  String? detail,
  bool forSet = false,
}) {
  final text = _credentialErrorText(code, status, forSet);
  return detail == null || detail.isEmpty ? text : '$text $detail';
}

String _credentialErrorText(
  String? code,
  int status,
  bool forSet,
) => switch (code) {
  'bad_name' when forSet =>
    'Set names are lowercase letters, digits and dashes, starting with a '
        'letter (up to 64).',
  'bad_name' =>
    'Names are capital letters, digits and underscores, starting with a '
        'letter (up to 64).',
  'bad_env' => 'That environment is not valid. Use dev or staging.',
  'bad_description' => 'The description is too long (up to 500 characters).',
  'bad_request_body' => 'The server could not read that request.',
  'name_taken' => 'You already have a credential with that name.',
  'bad_kind' => 'That kind of credential is not supported.',
  'bad_value' => 'That value was not accepted.',
  'bad_key' =>
    'That is not a private key Storm can read. Paste an OpenSSH private key; '
        'if it has a passphrase, enter it too.',
  'weak_key' => 'That key is too weak. Use ed25519, ECDSA or RSA 2048+.',
  'bad_scope' => 'That scope is not valid.',
  'unknown_host' => 'One of those hosts is no longer enrolled.',
  'bad_binding' => 'The allowed hosts or API settings are not valid.',
  'bad_url' =>
    'Addresses must start with https://, or http:// for your local network.',
  'prod_not_available' => kProdNotAvailable,
  'not_found' => 'That credential no longer exists.',
  'owner_only' => 'Credentials are managed by the server owner only.',
  'not_secret_kind' => 'Only secret credentials can be put in a set.',
  _ =>
    status == 404 || status == 405
        ? "This server can't keep credentials yet. Update Storm."
        : status == 403
        ? 'Credentials are managed by the server owner only.'
        : 'HTTP $status',
};

/// REST client for `/v1/credentials` and `/v1/credential-sets` (session
/// tier, owner only). Never logs a body.
class CredentialsApi {
  CredentialsApi({
    required this.baseUrl,
    required this.token,
    http.Client? client,
  }) : _client = client ?? http.Client();

  final String baseUrl;
  final String token;
  final http.Client _client;

  static const _base = '/v1/credentials';
  static const _sets = '/v1/credential-sets';

  Map<String, String> get _headers => {
    'Authorization': 'Bearer $token',
    'Content-Type': 'application/json',
  };

  Uri _uri(String path) => Uri.parse('$baseUrl$path');

  String _one(String id) => '$_base/${Uri.encodeComponent(id)}';

  dynamic _decode(http.Response r, {bool forSet = false}) {
    if (r.statusCode < 200 || r.statusCode >= 300) {
      String? code;
      String? detail;
      try {
        final body = jsonDecode(r.body);
        if (body is Map && body['error'] != null) code = '${body['error']}';
        if (body is Map && body['message'] is String) {
          detail = body['message'] as String;
        }
      } catch (_) {}
      throw CredentialRefusal(
        r.statusCode,
        describeCredentialError(
          code,
          r.statusCode,
          detail: detail,
          forSet: forSet,
        ),
        code,
      );
    }
    if (r.bodyBytes.isEmpty) return null;
    return jsonDecode(utf8.decode(r.bodyBytes));
  }

  CredentialView _view(http.Response r) =>
      CredentialView.fromJson(_decode(r) as Map<String, dynamic>);

  Future<CredentialList> list() async {
    final json =
        _decode(await _client.get(_uri(_base), headers: _headers))
            as Map<String, dynamic>;
    return CredentialList(
      credentials: [
        for (final c in json['credentials'] as List? ?? const [])
          CredentialView.fromJson(c as Map<String, dynamic>),
      ],
      sets: [
        for (final s in json['sets'] as List? ?? const [])
          CredentialSetView.fromJson(s as Map<String, dynamic>),
      ],
    );
  }

  /// A `secret` carries [value] or [generate]; `ssh` a [value] key (and
  /// maybe a [passphrase]) with [ssh]; `http` a [value] with [http].
  Future<CredentialView> create({
    required String name,
    required String kind,
    required CredentialScope scope,
    String description = '',
    String? env,
    CredentialValue? value,
    GenerateSpec? generate,
    String? passphrase,
    SshBinding? ssh,
    HttpBinding? http,
  }) async => _view(
    await _client.post(
      _uri(_base),
      headers: _headers,
      body: jsonEncode({
        'name': name,
        'kind': kind,
        'description': description,
        'env': env,
        'scope': scope.toJson(),
        if (value != null) 'value': value.toJson(),
        if (generate != null) 'generate': generate.toJson(),
        if (passphrase != null && passphrase.isNotEmpty)
          'passphrase': passphrase,
        'ssh': ?ssh?.toJson(),
        'http': ?http?.toJson(),
      }),
    ),
  );

  /// Replaces the value with [value], or a fresh one with [generate].
  Future<CredentialView> replaceValue(
    String id, {
    CredentialValue? value,
    GenerateSpec? generate,
    String? passphrase,
  }) async => _view(
    await _client.put(
      _uri('${_one(id)}/value'),
      headers: _headers,
      body: jsonEncode({
        if (value != null) 'value': value.toJson(),
        if (generate != null) 'generate': generate.toJson(),
        if (passphrase != null && passphrase.isNotEmpty)
          'passphrase': passphrase,
      }),
    ),
  );

  /// Only what is given changes. [clearEnv] sets `env` to none.
  Future<CredentialView> update(
    String id, {
    String? name,
    String? description,
    String? env,
    bool clearEnv = false,
    CredentialScope? scope,
    SshBinding? ssh,
    HttpBinding? http,
  }) async => _view(
    await _client.patch(
      _uri(_one(id)),
      headers: _headers,
      body: jsonEncode({
        'name': ?name,
        'description': ?description,
        if (clearEnv) 'env': null else 'env': ?env,
        'scope': ?scope?.toJson(),
        'ssh': ?ssh?.toJson(),
        'http': ?http?.toJson(),
      }),
    ),
  );

  Future<void> delete(String id) async {
    _decode(await _client.delete(_uri(_one(id)), headers: _headers));
  }

  Future<CredentialSetView> putSet(String name, List<String> members) async =>
      CredentialSetView.fromJson(
        _decode(
              await _client.put(
                _uri('$_sets/${Uri.encodeComponent(name)}'),
                headers: _headers,
                body: jsonEncode({'members': members}),
              ),
              forSet: true,
            )
            as Map<String, dynamic>,
      );

  Future<void> deleteSet(String name) async {
    _decode(
      await _client.delete(
        _uri('$_sets/${Uri.encodeComponent(name)}'),
        headers: _headers,
      ),
      forSet: true,
    );
  }

  void dispose() => _client.close();
}

/// How this client builds a [CredentialsApi], or null without a session.
/// Tests override it.
final credentialsApiFactoryProvider = Provider<CredentialsApi Function()?>((
  ref,
) {
  final session = ref.watch(sessionCredentialsProvider);
  if (session == null) return null;
  final (baseUrl, token) = session;
  final client = ref.watch(sessionClientProvider);
  return () => CredentialsApi(baseUrl: baseUrl, token: token, client: client);
});

/// The credentials list, refreshed on the agent list's interval. Null when
/// the server cannot be asked, or refuses.
final credentialsSummaryProvider = FutureProvider.autoDispose<CredentialList?>((
  ref,
) async {
  final timer = Timer(agentRefreshInterval, ref.invalidateSelf);
  ref.onDispose(timer.cancel);
  final api = ref.watch(credentialsApiFactoryProvider)?.call();
  if (api == null) return null;
  try {
    return await api.list();
  } catch (_) {
    return null;
  } finally {
    api.dispose();
  }
});

/// The Credentials nav dot: a credential whose value can no longer be read.
final credentialsAttentionProvider = Provider.autoDispose<bool>(
  (ref) => ref.watch(credentialsSummaryProvider).value?.needsAttention ?? false,
);
