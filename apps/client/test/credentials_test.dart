import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'package:storm/agent/agent_api.dart';
import 'package:storm/agent/agent_state.dart';
import 'package:storm/agent/credentials_api.dart';
import 'package:storm/agent/credentials_screen.dart';
import 'package:storm/ui/controls.dart' show StormToggle;
import 'package:storm/ui/theme.dart';
import 'package:storm/ui/widgets.dart' show MaskedTextController, StormInput;

/// Credential manager, client side (decision 165-2). The server is mocked to
/// the contract's REST shapes.
void main() {
  const canary = 'STORMCANARY-s3cr3t-value-0123456789';

  Map<String, dynamic> view(
    String id,
    String name,
    String kind, {
    String status = 'active',
    String? env,
    Map<String, dynamic>? scope,
    List<String> sets = const [],
    String description = '',
    Map<String, dynamic>? createdBy,
  }) => {
    'id': id,
    'name': name,
    'kind': kind,
    'description': description,
    'env': env,
    'scope': scope ?? {'kind': 'global'},
    'fingerprint': 'ab12cd34',
    'status': status,
    if (kind == 'ssh') ...{
      'public_key': 'ssh-ed25519 AAAAPUB homelab',
      'ssh': {
        'allowed_hosts': ['git.example.com ssh-ed25519 AAAA'],
      },
    },
    if (kind == 'http')
      'http': {
        'base_urls': ['https://api.example.com'],
        'attach': {'type': 'bearer'},
        'rules': {
          'methods': ['GET'],
          'path_prefixes': ['/v1/'],
        },
      },
    'readable_by_agents': kind == 'secret',
    'sets': sets,
    'created_by': createdBy,
    'created_at': '2026-11-29T10:00:00Z',
    'updated_at': '2026-11-29T10:00:00Z',
  };

  List<Map<String, dynamic>> sample() => [
    view('cred_1', 'CF_TOKEN', 'secret', sets: ['deploy'], description: 'DNS'),
    view('cred_2', 'HOMELAB', 'ssh', env: 'dev'),
    view(
      'cred_3',
      'GH_API',
      'http',
      scope: {
        'kind': 'hosts',
        'hosts': ['hst_1'],
      },
    ),
  ];

  /// A fake server holding the credentials, recording every request.
  (MockClient, List<http.Request>) server({
    List<Map<String, dynamic>>? credentials,
    List<Map<String, dynamic>> sets = const [],
    int? failWith,
    String errorCode = 'bad_value',
  }) {
    final seen = <http.Request>[];
    final creds = [...(credentials ?? sample())];
    final setViews = [...sets];
    final client = MockClient((req) async {
      seen.add(req);
      final path = req.url.path;
      if (path == '/v1/agent/hosts') {
        return http.Response(
          jsonEncode([
            {'id': 'hst_1', 'name': 'build-vm', 'status': 'online'},
            {'id': 'hst_2', 'name': 'laptop', 'status': 'offline'},
          ]),
          200,
        );
      }
      if (req.method != 'GET' && failWith != null) {
        return http.Response(jsonEncode({'error': errorCode}), failWith);
      }
      if (path == '/v1/credentials' && req.method == 'GET') {
        return http.Response(
          jsonEncode({'credentials': creds, 'sets': setViews}),
          200,
        );
      }
      if (path == '/v1/credentials' && req.method == 'POST') {
        final b = jsonDecode(req.body) as Map;
        final v = view('cred_new', b['name'] as String, b['kind'] as String);
        creds.add(v);
        return http.Response(jsonEncode(v), 201);
      }
      if (path.startsWith('/v1/credentials/') && req.method == 'DELETE') {
        creds.removeWhere((c) => c['id'] == path.split('/').last);
        return http.Response('', 204);
      }
      if (path.startsWith('/v1/credentials/')) {
        return http.Response(jsonEncode(creds.first), 200);
      }
      if (path.startsWith('/v1/credential-sets/')) {
        final name = path.split('/').last;
        if (req.method == 'DELETE') {
          setViews.removeWhere((s) => s['name'] == name);
          return http.Response('', 204);
        }
        final members = (jsonDecode(req.body) as Map)['members'] as List;
        final v = {
          'name': name,
          'members': [
            for (final c in creds)
              if (members.contains(c['id'])) {'id': c['id'], 'name': c['name']},
          ],
          'updated_at': '2026-11-29T10:00:00Z',
        };
        setViews
          ..removeWhere((s) => s['name'] == name)
          ..add(v);
        return http.Response(jsonEncode(v), 200);
      }
      return http.Response('{"error":"nope"}', 404);
    });
    return (client, seen);
  }

  CredentialsApi apiFor(MockClient c) =>
      CredentialsApi(baseUrl: 'http://s', token: 't', client: c);

  group('CredentialsApi', () {
    test('lists credentials and sets, never a value', () async {
      final (client, seen) = server(
        sets: [
          {
            'name': 'deploy',
            'members': [
              {'id': 'cred_1', 'name': 'CF_TOKEN'},
            ],
          },
        ],
      );
      final list = await apiFor(client).list();
      expect(seen.single.headers['Authorization'], 'Bearer t');
      expect(list.credentials.map((c) => c.name), [
        'CF_TOKEN',
        'HOMELAB',
        'GH_API',
      ]);
      final secret = list.credentials[0];
      expect(secret.readableByAgents, isTrue);
      expect(secret.sets, ['deploy']);
      final ssh = list.credentials[1];
      expect(ssh.publicKey, startsWith('ssh-ed25519'));
      expect(ssh.ssh!.allowedHosts, hasLength(1));
      expect(ssh.env, 'dev');
      final h = list.credentials[2];
      expect(h.scope.kind, 'hosts');
      expect(h.scope.hosts, ['hst_1']);
      expect(h.http!.attachType, 'bearer');
      expect(h.http!.methods, ['GET']);
      expect(h.http!.pathPrefixes, ['/v1/']);
      expect(h.http!.substitution, isFalse);
      expect(list.sets.single.members.single.name, 'CF_TOKEN');
      expect(list.needsAttention, isFalse);
    });

    test('needs_value is attention', () async {
      final (client, _) = server(
        credentials: [view('cred_1', 'A', 'secret', status: 'needs_value')],
      );
      final list = await apiFor(client).list();
      expect(list.credentials.single.needsValue, isTrue);
      expect(list.needsAttention, isTrue);
    });

    test('create sends the contract body for each kind', () async {
      final (client, seen) = server();
      final api = apiFor(client);
      await api.create(
        name: 'A_KEY',
        kind: 'secret',
        scope: const CredentialScope.global(),
        value: const CredentialValue.text(canary),
        env: 'dev',
        description: 'd',
      );
      var b = jsonDecode(seen.last.body) as Map;
      expect(seen.last.method, 'POST');
      expect(seen.last.url.path, '/v1/credentials');
      expect(b['value'], canary);
      expect(b['env'], 'dev');
      expect(b['scope'], {'kind': 'global'});
      expect(b.containsKey('generate'), isFalse);

      await api.create(
        name: 'GEN',
        kind: 'secret',
        scope: const CredentialScope.workspaces(['/srv/app']),
        generate: const GenerateSpec(length: 40, charset: 'hex'),
      );
      b = jsonDecode(seen.last.body) as Map;
      expect(b['generate'], {'length': 40, 'charset': 'hex'});
      expect(b.containsKey('value'), isFalse);
      expect(b['scope'], {
        'kind': 'workspaces',
        'workspaces': ['/srv/app'],
      });

      await api.create(
        name: 'KEY',
        kind: 'ssh',
        scope: const CredentialScope.hosts(['hst_1']),
        value: const CredentialValue.text('-----BEGIN-----\nx\n-----END-----'),
        passphrase: 'pw',
        ssh: const SshBinding(allowedHosts: ['h ssh-ed25519 AAAA']),
      );
      b = jsonDecode(seen.last.body) as Map;
      expect(b['passphrase'], 'pw');
      expect(b['ssh'], {
        'allowed_hosts': ['h ssh-ed25519 AAAA'],
      });
      expect(b['scope'], {
        'kind': 'hosts',
        'hosts': ['hst_1'],
      });

      await api.create(
        name: 'API',
        kind: 'http',
        scope: const CredentialScope.global(),
        value: CredentialValue.basic('u', 'p'),
        http: const HttpBinding(
          baseUrls: ['https://a.example'],
          attachType: 'basic',
          methods: ['GET'],
        ),
      );
      b = jsonDecode(seen.last.body) as Map;
      expect(b['value'], {'username': 'u', 'password': 'p'});
      expect(b['http'], {
        'base_urls': ['https://a.example'],
        'attach': {'type': 'basic'},
        'rules': {
          'methods': ['GET'],
        },
      });
    });

    test('http substitution round-trips and defaults to false', () {
      HttpBinding parse(Map<String, dynamic> extra) => HttpBinding.fromJson({
        'base_urls': ['https://a.example'],
        'attach': {'type': 'bearer'},
        ...extra,
      });
      expect(parse({}).substitution, isFalse);
      expect(parse({}).toJson().containsKey('substitution'), isFalse);
      final on = parse({'substitution': true});
      expect(on.substitution, isTrue);
      expect(on.toJson()['substitution'], isTrue);
      expect(HttpBinding.fromJson(on.toJson()).substitution, isTrue);
    });

    test('replace, update, delete and sets hit their routes', () async {
      final (client, seen) = server();
      final api = apiFor(client);
      await api.replaceValue(
        'cred_1',
        value: const CredentialValue.text(canary),
      );
      expect(seen.last.method, 'PUT');
      expect(seen.last.url.path, '/v1/credentials/cred_1/value');
      expect(jsonDecode(seen.last.body), {'value': canary});

      await api.replaceValue('cred_1', generate: const GenerateSpec());
      expect(jsonDecode(seen.last.body), {
        'generate': {'length': 32, 'charset': 'alnum'},
      });

      await api.update('cred_1', description: 'x', clearEnv: true);
      expect(seen.last.method, 'PATCH');
      expect(seen.last.url.path, '/v1/credentials/cred_1');
      expect(jsonDecode(seen.last.body), {'description': 'x', 'env': null});

      await api.update('cred_1', env: 'staging');
      expect(jsonDecode(seen.last.body), {'env': 'staging'});

      await api.delete('cred_1');
      expect(seen.last.method, 'DELETE');
      expect(seen.last.url.path, '/v1/credentials/cred_1');

      final set = await api.putSet('deploy', ['cred_2', 'cred_1']);
      expect(seen.last.method, 'PUT');
      expect(seen.last.url.path, '/v1/credential-sets/deploy');
      expect(jsonDecode(seen.last.body), {
        'members': ['cred_2', 'cred_1'],
      });
      expect(set.name, 'deploy');

      await api.deleteSet('deploy');
      expect(seen.last.method, 'DELETE');
      expect(seen.last.url.path, '/v1/credential-sets/deploy');
    });

    test('every error code reads as words', () async {
      for (final code in [
        'bad_name',
        'name_taken',
        'bad_kind',
        'bad_value',
        'bad_key',
        'weak_key',
        'bad_scope',
        'unknown_host',
        'bad_binding',
        'bad_url',
        'bad_env',
        'bad_description',
        'bad_request_body',
        'prod_not_available',
        'not_found',
        'owner_only',
        'not_secret_kind',
      ]) {
        final (client, _) = server(failWith: 422, errorCode: code);
        try {
          await apiFor(client).delete('x');
          fail('expected a refusal for $code');
        } on CredentialRefusal catch (e) {
          expect(e.code, code);
          expect(e.message, isNot('HTTP 422'), reason: code);
          expect(e.message, isNot(code), reason: code);
        }
      }
      expect(
        describeCredentialError('prod_not_available', 422),
        kProdNotAvailable,
      );
      expect(describeCredentialError(null, 403), contains('owner'));
      expect(
        describeCredentialError('bad_key', 422, detail: 'only ed25519.'),
        endsWith(' only ed25519.'),
      );
      expect(
        describeCredentialError('bad_name', 422, forSet: true),
        contains('lowercase'),
      );
      expect(describeCredentialError('bad_name', 422), contains('capital'));
      expect(describeCredentialError(null, 404), contains('Update Storm'));
    });

    test('a value is not in a refusal, a view, or its own text', () async {
      final client = MockClient(
        (req) async => http.Response('{"error":"bad_value"}', 422),
      );
      try {
        await apiFor(client).create(
          name: 'X',
          kind: 'secret',
          scope: const CredentialScope.global(),
          value: const CredentialValue.text(canary),
        );
        fail('expected a refusal');
      } on CredentialRefusal catch (e) {
        expect('$e ${e.message} ${e.code}', isNot(contains(canary)));
      }
      expect(
        const CredentialValue.text(canary).toString(),
        isNot(contains(canary)),
      );
      expect(
        CredentialValue.basic('u', canary).toString(),
        isNot(contains(canary)),
      );
    });

    test('the summary provider keeps views only', () async {
      final (client, _) = server(
        credentials: [view('cred_1', 'A', 'secret', status: 'needs_value')],
      );
      final c = ProviderContainer(
        overrides: [
          credentialsApiFactoryProvider.overrideWithValue(() => apiFor(client)),
        ],
      );
      addTearDown(c.dispose);
      c.listen(credentialsAttentionProvider, (_, _) {});
      await c.read(credentialsSummaryProvider.future);
      expect(c.read(credentialsAttentionProvider), isTrue);
    });

    test('no provider holds a submitted value afterwards', () async {
      final (client, _) = server();
      final c = ProviderContainer(
        overrides: [
          credentialsApiFactoryProvider.overrideWithValue(() => apiFor(client)),
        ],
      );
      addTearDown(c.dispose);
      final api = c.read(credentialsApiFactoryProvider)!();
      await api.create(
        name: 'X',
        kind: 'secret',
        scope: const CredentialScope.global(),
        value: const CredentialValue.text(canary),
      );
      final list = await c.read(credentialsSummaryProvider.future);
      for (final cred in list!.credentials) {
        expect(
          '${cred.name} ${cred.description} ${cred.fingerprint} ${cred.publicKey}',
          isNot(contains(canary)),
        );
      }
      expect(c.read(credentialsAttentionProvider), isFalse);
    });
  });

  group('the Credentials page', () {
    Widget app(MockClient client) => ProviderScope(
      overrides: [
        agentApiFactoryProvider.overrideWithValue(
          () => AgentApi(baseUrl: 'http://s', token: 't', client: client),
        ),
        credentialsApiFactoryProvider.overrideWithValue(() => apiFor(client)),
      ],
      child: MaterialApp(
        theme: StormTheme.light(),
        home: Builder(
          builder: (context) => MediaQuery(
            data: MediaQuery.of(context).copyWith(size: const Size(1280, 1600)),
            child: const Scaffold(body: CredentialsScreen()),
          ),
        ),
      ),
    );

    Future<void> pumpPage(WidgetTester tester, MockClient client) async {
      tester.view.physicalSize = const Size(1280, 1600);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      await tester.pumpWidget(app(client));
      await tester.pumpAndSettle();
    }

    Finder input(String key) => find.descendant(
      of: find.byKey(Key(key)),
      matching: find.byType(TextField),
    );

    Future<void> type(WidgetTester tester, String key, String text) async {
      await tester.ensureVisible(input(key));
      await tester.enterText(input(key), text);
      await tester.pump();
    }

    Future<void> tapKey(WidgetTester tester, String key) async {
      final f = find.byKey(Key(key));
      await tester.ensureVisible(f);
      await tester.pumpAndSettle();
      await tester.tap(f);
      await tester.pumpAndSettle();
    }

    Future<void> openAdd(WidgetTester tester) =>
        tapKey(tester, 'credential-add');

    Map<String, dynamic> lastBody(List<http.Request> seen) =>
        jsonDecode(seen.last.body) as Map<String, dynamic>;

    setUp(() => SharedPreferences.setMockInitialValues({}));

    testWidgets('lists by kind with what each one is', (tester) async {
      final (client, _) = server();
      await pumpPage(tester, client);

      expect(find.byKey(const Key('credentials-note')), findsOneWidget);
      expect(find.text('SECRET'), findsOneWidget);
      expect(find.text('SSH KEY'), findsOneWidget);
      expect(find.text('HTTP API'), findsOneWidget);
      expect(find.text('CF_TOKEN'), findsOneWidget);
      expect(find.text('DNS'), findsOneWidget);
      expect(find.byKey(const Key('cred-readable-cred_1')), findsOneWidget);
      expect(find.text('Agents can read this'), findsOneWidget);
      expect(find.byKey(const Key('cred-readable-cred_2')), findsNothing);
      expect(find.byKey(const Key('cred-fingerprint-cred_1')), findsOneWidget);
      expect(find.text('ab12cd34'), findsNWidgets(3));
      expect(find.text('dev'), findsOneWidget);
      expect(find.textContaining('Everywhere'), findsNWidgets(2));
      expect(find.textContaining('Host: build-vm'), findsOneWidget);
      expect(find.textContaining('In deploy'), findsOneWidget);
      expect(find.byKey(const Key('cred-copy-cred_2')), findsOneWidget);
      expect(find.byKey(const Key('cred-copy-cred_1')), findsNothing);
    });

    testWidgets('a credential an agent made is tagged', (tester) async {
      final (client, _) = server(
        credentials: [
          view(
            'cred_1',
            'A',
            'secret',
            createdBy: {'session': 'ses_1', 'host': 'hst_1'},
          ),
          view('cred_2', 'B', 'secret'),
        ],
      );
      await pumpPage(tester, client);
      expect(find.byKey(const Key('cred-agent-cred_1')), findsOneWidget);
      expect(find.byKey(const Key('cred-agent-cred_2')), findsNothing);
      expect(find.text('Made by an agent'), findsOneWidget);
    });

    testWidgets('the empty state gives an example', (tester) async {
      final (client, _) = server(credentials: []);
      await pumpPage(tester, client);
      expect(find.byKey(const Key('credentials-empty')), findsOneWidget);
      expect(find.textContaining('homelab SSH key'), findsOneWidget);
      expect(find.byKey(const Key('credential-add')), findsOneWidget);
    });

    testWidgets('a credential that needs a value is flagged', (tester) async {
      final (client, _) = server(
        credentials: [view('cred_1', 'A', 'secret', status: 'needs_value')],
      );
      await pumpPage(tester, client);
      expect(find.byKey(const Key('cred-status-cred_1')), findsOneWidget);
      expect(find.text('Needs a value'), findsOneWidget);
    });

    testWidgets('adds a secret: the name is capitalised and checked live', (
      tester,
    ) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await openAdd(tester);

      await type(tester, 'cred-name', 'my_token');
      expect(
        tester.widget<TextField>(input('cred-name')).controller!.text,
        'MY_TOKEN',
      );
      expect(find.byKey(const Key('cred-name-problem')), findsNothing);
      await type(tester, 'cred-name', '1abc');
      expect(find.byKey(const Key('cred-name-problem')), findsOneWidget);

      await type(tester, 'cred-name', 'my_token');
      await type(tester, 'cred-description', 'for tests');
      final value = tester.widget<TextField>(input('cred-value'));
      expect(value.controller, isA<MaskedTextController>());
      expect(value.maxLines, greaterThan(1));
      expect(value.enableSuggestions, isFalse);
      expect(value.enableIMEPersonalizedLearning, isFalse);
      expect(value.contextMenuBuilder, StormInput.withoutCopyOrCut);
      await type(tester, 'cred-value', canary);
      await tapKey(tester, 'cred-env-staging');
      await tapKey(tester, 'cred-save');

      final post = seen.where((r) => r.method == 'POST').single;
      final b = jsonDecode(post.body) as Map;
      expect(b['name'], 'MY_TOKEN');
      expect(b['kind'], 'secret');
      expect(b['value'], canary);
      expect(b['env'], 'staging');
      expect(b['description'], 'for tests');
      expect(b['scope'], {'kind': 'global'});
      expect(find.byKey(const Key('cred-save')), findsNothing);
      expect(find.text('MY_TOKEN'), findsOneWidget);
      expect(find.textContaining(canary), findsNothing);
    });

    testWidgets('prod is shown but cannot be chosen', (tester) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await openAdd(tester);
      expect(find.byKey(const Key('cred-prod-note')), findsOneWidget);
      expect(
        find.textContaining('Prod credentials come with approvals'),
        findsOneWidget,
      );
      await tapKey(tester, 'cred-env-prod');
      await type(tester, 'cred-name', 'A');
      await type(tester, 'cred-value', 'v');
      await tapKey(tester, 'cred-save');
      expect(
        lastBody(seen.where((r) => r.method == 'POST').toList())['env'],
        isNull,
      );
    });

    testWidgets('generates a secret instead of pasting one', (tester) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await openAdd(tester);
      await type(tester, 'cred-name', 'GEN');
      await tapKey(tester, 'cred-mode-generate');
      expect(find.byKey(const Key('cred-value')), findsNothing);
      await type(tester, 'cred-length', '64');
      await tapKey(tester, 'cred-charset-hex');
      await tapKey(tester, 'cred-save');
      final b = lastBody(seen.where((r) => r.method == 'POST').toList());
      expect(b['generate'], {'length': 64, 'charset': 'hex'});
      expect(b.containsKey('value'), isFalse);
    });

    testWidgets('a short generated length is refused before sending', (
      tester,
    ) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await openAdd(tester);
      await type(tester, 'cred-name', 'GEN');
      await tapKey(tester, 'cred-mode-generate');
      await type(tester, 'cred-length', '4');
      await tapKey(tester, 'cred-save');
      expect(find.byKey(const Key('cred-problem')), findsOneWidget);
      expect(seen.where((r) => r.method == 'POST'), isEmpty);
    });

    testWidgets('validation stops an empty form', (tester) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await openAdd(tester);
      await tapKey(tester, 'cred-save');
      expect(find.text('Give it a name.'), findsOneWidget);
      await type(tester, 'cred-name', 'OK');
      await tapKey(tester, 'cred-save');
      expect(find.textContaining('Enter the value'), findsOneWidget);
      expect(seen.where((r) => r.method == 'POST'), isEmpty);
    });

    testWidgets('a refusal from the server shows beside the fields', (
      tester,
    ) async {
      final (client, _) = server(failWith: 409, errorCode: 'name_taken');
      await pumpPage(tester, client);
      await openAdd(tester);
      await type(tester, 'cred-name', 'CF_TOKEN');
      await type(tester, 'cred-value', 'v');
      await tapKey(tester, 'cred-save');
      expect(find.textContaining('already have a credential'), findsOneWidget);
      expect(find.byKey(const Key('cred-save')), findsOneWidget);
    });

    testWidgets('scope: ticks hosts, or lists workspace paths', (tester) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await openAdd(tester);
      await type(tester, 'cred-name', 'A');
      await type(tester, 'cred-value', 'v');
      await tapKey(tester, 'cred-scope-hosts');
      await tapKey(tester, 'cred-save');
      expect(find.textContaining('Tick at least one host'), findsOneWidget);
      await tapKey(tester, 'cred-host-hst_1');
      await tapKey(tester, 'cred-save');
      final b = lastBody(seen.where((r) => r.method == 'POST').toList());
      expect(b['scope'], {
        'kind': 'hosts',
        'hosts': ['hst_1'],
      });

      await openAdd(tester);
      await type(tester, 'cred-name', 'B');
      await type(tester, 'cred-value', 'v');
      await tapKey(tester, 'cred-scope-workspaces');
      await type(tester, 'cred-workspaces', 'relative/path');
      await tapKey(tester, 'cred-save');
      expect(find.textContaining('start with /'), findsOneWidget);
      await type(tester, 'cred-workspaces', '/srv/a\n\n /srv/b ');
      await tapKey(tester, 'cred-save');
      final w = lastBody(seen.where((r) => r.method == 'POST').toList());
      expect(w['scope'], {
        'kind': 'workspaces',
        'workspaces': ['/srv/a', '/srv/b'],
      });
    });

    testWidgets('adds an SSH key: masked, multiline, with allowed hosts', (
      tester,
    ) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await openAdd(tester);
      await tapKey(tester, 'cred-kind-ssh');
      await type(tester, 'cred-name', 'HOMELAB2');
      const key =
          '-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\nBBBB\n'
          '-----END OPENSSH PRIVATE KEY-----';
      await type(tester, 'cred-ssh-key', key);
      final field = tester.widget<TextField>(input('cred-ssh-key'));
      expect(field.controller, isA<MaskedTextController>());
      expect(field.controller!.text, key);
      final span = field.controller!.buildTextSpan(
        context: tester.element(input('cred-ssh-key')),
        withComposing: false,
      );
      expect(span.toPlainText(), isNot(contains('AAAA')));
      expect(span.toPlainText(), contains('\n'));
      expect(
        tester.widget<TextField>(input('cred-passphrase')).obscureText,
        isTrue,
      );
      expect(find.textContaining('ssh-keyscan host'), findsOneWidget);

      await tapKey(tester, 'cred-save');
      expect(
        find.textContaining('Add at least one allowed host'),
        findsOneWidget,
      );
      await type(tester, 'cred-passphrase', 'pw');
      await type(
        tester,
        'cred-allowed-hosts',
        'git.example.com ssh-ed25519 AAAAC3',
      );
      await tapKey(tester, 'cred-save');

      final b = lastBody(seen.where((r) => r.method == 'POST').toList());
      expect(b['kind'], 'ssh');
      expect(b['value'], key);
      expect(b['passphrase'], 'pw');
      expect(b['ssh'], {
        'allowed_hosts': ['git.example.com ssh-ed25519 AAAAC3'],
      });
    });

    testWidgets('adds an HTTP API with a bearer token and rules', (
      tester,
    ) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await openAdd(tester);
      await tapKey(tester, 'cred-kind-http');
      await type(tester, 'cred-name', 'CF_API');
      await type(
        tester,
        'cred-urls',
        'https://api.cloudflare.com\nhttps://b.example',
      );
      expect(tester.widget<TextField>(input('cred-token')).obscureText, isTrue);
      await type(tester, 'cred-token', canary);
      await type(tester, 'cred-methods', 'get, post');
      await type(tester, 'cred-prefixes', '/client/v4/');
      await tapKey(tester, 'cred-save');
      final b = lastBody(seen.where((r) => r.method == 'POST').toList());
      expect(b['value'], canary);
      expect(b['http'], {
        'base_urls': ['https://api.cloudflare.com', 'https://b.example'],
        'attach': {'type': 'bearer'},
        'rules': {
          'methods': ['GET', 'POST'],
          'path_prefixes': ['/client/v4/'],
        },
      });
    });

    testWidgets('HTTP substitution is off by default and sent when on', (
      tester,
    ) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await openAdd(tester);
      await tapKey(tester, 'cred-kind-http');
      await type(tester, 'cred-name', 'CF_API');
      await type(tester, 'cred-urls', 'https://a.example');
      await type(tester, 'cred-token', canary);
      expect(
        tester
            .widget<StormToggle>(find.byKey(const Key('cred-substitution')))
            .value,
        isFalse,
      );
      expect(find.byKey(const Key('cred-substitution-risk')), findsNothing);
      expect(
        find.text('Allow {{cred:CF_API}} in request bodies'),
        findsOneWidget,
      );
      await tapKey(tester, 'cred-substitution');
      expect(find.byKey(const Key('cred-substitution-risk')), findsOneWidget);
      await tapKey(tester, 'cred-save');
      final post = seen.where((r) => r.method == 'POST').single;
      expect((jsonDecode(post.body) as Map)['http']['substitution'], isTrue);
    });

    testWidgets(
      'editing an HTTP API sends the binding when substitution changes',
      (tester) async {
        final cred = view('cred_3', 'GH_API', 'http');
        (cred['http'] as Map)['substitution'] = true;
        final (client, seen) = server(credentials: [cred]);
        await pumpPage(tester, client);
        expect(find.textContaining('Bearer token'), findsOneWidget);
        expect(find.textContaining('https://api.example.com'), findsOneWidget);
        expect(find.textContaining('{{cred:GH_API}} allowed'), findsOneWidget);
        await tapKey(tester, 'cred-edit-cred_3');
        expect(
          tester
              .widget<StormToggle>(find.byKey(const Key('cred-substitution')))
              .value,
          isTrue,
        );
        await tapKey(tester, 'cred-substitution');
        await tapKey(tester, 'cred-save');
        final patch = seen.where((r) => r.method == 'PATCH').single;
        expect((jsonDecode(patch.body) as Map).keys, ['http']);
        expect(
          ((jsonDecode(patch.body) as Map)['http'] as Map).containsKey(
            'substitution',
          ),
          isFalse,
        );
      },
    );

    testWidgets('HTTP attach types: basic takes two fields, header a name', (
      tester,
    ) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await openAdd(tester);
      await tapKey(tester, 'cred-kind-http');
      await type(tester, 'cred-name', 'BASIC_API');
      await type(tester, 'cred-urls', 'https://a.example');
      await tapKey(tester, 'cred-attach-basic');
      expect(find.byKey(const Key('cred-token')), findsNothing);
      await type(tester, 'cred-username', 'me');
      await type(tester, 'cred-password', canary);
      await tapKey(tester, 'cred-save');
      var b = lastBody(seen.where((r) => r.method == 'POST').toList());
      expect(b['value'], {'username': 'me', 'password': canary});

      await openAdd(tester);
      await tapKey(tester, 'cred-kind-http');
      await type(tester, 'cred-name', 'HDR_API');
      await type(tester, 'cred-urls', 'https://a.example');
      await tapKey(tester, 'cred-attach-header');
      await type(tester, 'cred-token', 't');
      await tapKey(tester, 'cred-save');
      expect(find.text('Name the header.'), findsOneWidget);
      await type(tester, 'cred-attach-name', 'X-Api-Key');
      await tapKey(tester, 'cred-save');
      b = lastBody(seen.where((r) => r.method == 'POST').toList());
      expect(b['http'], {
        'base_urls': ['https://a.example'],
        'attach': {'type': 'header', 'name': 'X-Api-Key'},
      });
    });

    testWidgets('edit changes metadata and scope, not the value', (
      tester,
    ) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await tapKey(tester, 'cred-edit-cred_2');
      expect(find.byKey(const Key('cred-value')), findsNothing);
      expect(find.byKey(const Key('cred-ssh-key')), findsNothing);
      await type(tester, 'cred-description', 'my lab');
      await tapKey(tester, 'cred-env-none');
      await tapKey(tester, 'cred-save');
      final patch = seen.where((r) => r.method == 'PATCH').single;
      expect(patch.url.path, '/v1/credentials/cred_2');
      final b = jsonDecode(patch.body) as Map;
      expect(b['description'], 'my lab');
      expect(b['env'], isNull);
      expect(b.containsKey('env'), isTrue);
      expect(b.keys.toSet(), {'description', 'env'});
    });

    testWidgets('the copy and cut shortcuts do nothing in a value field', (
      tester,
    ) async {
      final clip = <String>['before'];
      tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        SystemChannels.platform,
        (call) async {
          if (call.method == 'Clipboard.setData') {
            clip.add((call.arguments as Map)['text'] as String);
          }
          if (call.method == 'Clipboard.getData') return {'text': clip.last};
          return null;
        },
      );
      addTearDown(
        () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
          SystemChannels.platform,
          null,
        ),
      );
      final (client, _) = server();
      await pumpPage(tester, client);
      await openAdd(tester);
      await type(tester, 'cred-value', canary);
      await tester.tap(input('cred-value'));
      await tester.pump();
      for (final modifier in [
        LogicalKeyboardKey.controlLeft,
        LogicalKeyboardKey.metaLeft,
      ]) {
        await tester.sendKeyDownEvent(modifier);
        await tester.sendKeyEvent(LogicalKeyboardKey.keyA);
        await tester.sendKeyEvent(LogicalKeyboardKey.keyC);
        await tester.sendKeyEvent(LogicalKeyboardKey.keyX);
        await tester.sendKeyUpEvent(modifier);
        await tester.pump();
      }
      expect(clip, ['before']);
      expect(
        tester.widget<TextField>(input('cred-value')).controller!.text,
        canary,
      );
    });

    testWidgets('an edit with no change sends nothing', (tester) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await tapKey(tester, 'cred-edit-cred_2');
      await tapKey(tester, 'cred-save');
      expect(seen.where((r) => r.method == 'PATCH'), isEmpty);
      expect(find.byKey(const Key('cred-save')), findsNothing);
    });

    testWidgets('a description-only edit sends only the description', (
      tester,
    ) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await tapKey(tester, 'cred-edit-cred_3');
      await type(tester, 'cred-description', 'github');
      await tapKey(tester, 'cred-save');
      final patch = seen.where((r) => r.method == 'PATCH').single;
      expect(jsonDecode(patch.body), {'description': 'github'});
    });

    testWidgets('a multiline secret keeps its newlines', (tester) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await openAdd(tester);
      await type(tester, 'cred-name', 'PEM');
      await type(tester, 'cred-value', 'line one\nline two');
      await tapKey(tester, 'cred-save');
      final post = seen.where((r) => r.method == 'POST').single;
      expect((jsonDecode(post.body) as Map)['value'], 'line one\nline two');
    });

    testWidgets('the attach type cannot cross the basic boundary on edit', (
      tester,
    ) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await tapKey(tester, 'cred-edit-cred_3');
      await tapKey(tester, 'cred-attach-basic');
      await tapKey(tester, 'cred-attach-header');
      await tapKey(tester, 'cred-attach-query');
      await type(tester, 'cred-attach-name', 'api_key');
      await tapKey(tester, 'cred-save');
      final patch = seen.where((r) => r.method == 'PATCH').single;
      expect(((jsonDecode(patch.body) as Map)['http'] as Map)['attach'], {
        'type': 'query',
        'name': 'api_key',
      });
    });

    testWidgets('workspace paths may be Windows paths', (tester) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await openAdd(tester);
      await type(tester, 'cred-name', 'WIN');
      await type(tester, 'cred-value', 'v');
      await tapKey(tester, 'cred-scope-workspaces');
      await type(tester, 'cred-workspaces', 'C:\\work\nD:/play');
      await tapKey(tester, 'cred-save');
      final post = seen.where((r) => r.method == 'POST').single;
      expect((jsonDecode(post.body) as Map)['scope'], {
        'kind': 'workspaces',
        'workspaces': ['C:\\work', 'D:/play'],
      });
    });

    testWidgets('leaving the page mid-load does not touch ref', (tester) async {
      final gate = Completer<void>();
      final slow = MockClient((req) async {
        await gate.future;
        return http.Response(
          req.url.path == '/v1/agent/hosts'
              ? '[]'
              : '{"credentials":[],"sets":[]}',
          200,
        );
      });
      tester.view.physicalSize = const Size(1280, 1600);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      await tester.pumpWidget(app(slow));
      await tester.pump();
      await tester.pumpWidget(const SizedBox());
      gate.complete();
      await tester.pumpAndSettle();
      expect(tester.takeException(), isNull);
    });

    testWidgets('replace sends a new value, or regenerates', (tester) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await tapKey(tester, 'cred-replace-cred_1');
      await type(tester, 'cred-value', canary);
      await tapKey(tester, 'cred-save');
      var put = seen.where((r) => r.method == 'PUT').last;
      expect(put.url.path, '/v1/credentials/cred_1/value');
      expect(jsonDecode(put.body), {'value': canary});

      await tapKey(tester, 'cred-replace-cred_1');
      await tapKey(tester, 'cred-mode-generate');
      await tapKey(tester, 'cred-save');
      put = seen.where((r) => r.method == 'PUT').last;
      expect(jsonDecode(put.body), {
        'generate': {'length': 32, 'charset': 'alnum'},
      });
    });

    testWidgets('delete asks first, then removes it', (tester) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await tapKey(tester, 'cred-delete-cred_1');
      expect(find.text('Delete CF_TOKEN?'), findsOneWidget);
      expect(find.textContaining('removed from deploy'), findsOneWidget);
      await tester.tap(find.text('Cancel'));
      await tester.pumpAndSettle();
      expect(seen.where((r) => r.method == 'DELETE'), isEmpty);

      await tapKey(tester, 'cred-delete-cred_1');
      await tapKey(tester, 'cred-delete-confirm');
      expect(
        seen.where((r) => r.method == 'DELETE').single.url.path,
        '/v1/credentials/cred_1',
      );
      expect(find.text('CF_TOKEN'), findsNothing);
    });

    testWidgets('copies an SSH public key', (tester) async {
      final (client, _) = server();
      await pumpPage(tester, client);
      final copied = <String>[];
      tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        SystemChannels.platform,
        (call) async {
          if (call.method == 'Clipboard.setData') {
            copied.add((call.arguments as Map)['text'] as String);
          }
          return null;
        },
      );
      addTearDown(
        () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
          SystemChannels.platform,
          null,
        ),
      );
      final copy = find.byKey(const Key('cred-copy-cred_2'));
      await tester.ensureVisible(copy);
      await tester.pumpAndSettle();
      await tester.tap(copy);
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 300));
      expect(copied, ['ssh-ed25519 AAAAPUB homelab']);
      expect(find.text('Public key copied.'), findsOneWidget);
    });

    testWidgets('sets: create from secrets, then delete', (tester) async {
      final (client, seen) = server(
        credentials: [
          view('cred_1', 'CF_TOKEN', 'secret'),
          view('cred_4', 'DB_PASS', 'secret'),
          view('cred_2', 'HOMELAB', 'ssh'),
        ],
      );
      await pumpPage(tester, client);
      await tapKey(tester, 'set-add');
      expect(find.byKey(const Key('set-member-cred_2')), findsNothing);
      await type(tester, 'set-name', 'Deploy');
      expect(
        tester.widget<TextField>(input('set-name')).controller!.text,
        'deploy',
      );
      await tapKey(tester, 'set-save');
      expect(find.textContaining('Tick at least one'), findsOneWidget);
      await tapKey(tester, 'set-member-cred_4');
      await tapKey(tester, 'set-member-cred_1');
      await tapKey(tester, 'set-save');
      final put = seen.where((r) => r.method == 'PUT').single;
      expect(put.url.path, '/v1/credential-sets/deploy');
      expect(jsonDecode(put.body), {
        'members': ['cred_1', 'cred_4'],
      });
      expect(find.byKey(const Key('set-deploy')), findsOneWidget);
      expect(find.text('CF_TOKEN, DB_PASS'), findsOneWidget);

      await tapKey(tester, 'set-delete-deploy');
      await tapKey(tester, 'set-delete-confirm');
      expect(
        seen.where((r) => r.method == 'DELETE').single.url.path,
        '/v1/credential-sets/deploy',
      );
      expect(find.byKey(const Key('set-deploy')), findsNothing);
    });

    testWidgets('a new set cannot reuse the name of one that exists', (
      tester,
    ) async {
      final (client, seen) = server(
        credentials: [view('cred_1', 'CF_TOKEN', 'secret')],
        sets: [
          {
            'name': 'deploy',
            'members': [
              {'id': 'cred_1', 'name': 'CF_TOKEN'},
            ],
            'updated_at': '2026-11-29T10:00:00Z',
          },
        ],
      );
      await pumpPage(tester, client);
      await tapKey(tester, 'set-add');
      await type(tester, 'set-name', 'deploy');
      await tapKey(tester, 'set-member-cred_1');
      await tapKey(tester, 'set-save');
      expect(find.byKey(const Key('set-problem')), findsOneWidget);
      expect(seen.where((r) => r.method == 'PUT'), isEmpty);
    });

    testWidgets('a set name must match the contract', (tester) async {
      final (client, seen) = server();
      await pumpPage(tester, client);
      await tapKey(tester, 'set-add');
      await type(tester, 'set-name', '9bad');
      await tapKey(tester, 'set-member-cred_1');
      await tapKey(tester, 'set-save');
      expect(find.byKey(const Key('set-problem')), findsOneWidget);
      expect(seen.where((r) => r.method == 'PUT'), isEmpty);
    });
  });
}
