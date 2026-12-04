import 'dart:async';

import 'package:drift/native.dart';
import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;

import 'package:storm/agent/agent_api.dart';
import 'package:storm/agent/agent_events.dart';
import 'package:storm/agent/agent_state.dart';
import 'package:storm/agent/claude_login_api.dart'
    show claudeLoginApiFactoryProvider;
import 'package:storm/agent/credentials_api.dart'
    show CredentialsApi, credentialsApiFactoryProvider;
import 'package:storm/agent/integrations_api.dart';
import 'package:storm/agent/integrations_screen.dart'
    show integrationsApiFactoryProvider, oauthSupportedProvider;
import 'package:storm/agent/oauth_links.dart';
import 'package:storm/agent/session_keep_alive.dart';
import 'package:storm/agent/terminal_events.dart';
import 'package:storm/agent/unified_push.dart'
    show UnifiedPushController, unifiedPushControllerProvider;
import 'package:storm/api/models.dart';
import 'package:storm/api/storm_connection.dart';
import 'package:storm/api/storm_api.dart';
import 'package:storm/cache/cache_db.dart';
import 'package:storm/router.dart';
import 'package:storm/state/app_state.dart';
import 'package:storm/state/client_version.dart';
import 'package:storm/state/feedback_state.dart'
    show feedbackApiFactoryProvider;
import 'package:storm/state/nav_memory.dart';
import 'package:storm/sync/sync_engine.dart';
import 'package:storm/ui/lan_servers.dart';
import 'package:storm/ui/theme.dart';
import 'package:storm/ui/themes/theme_library.dart';

import 'fake_server.dart';
import 'lan_fakes.dart';

/// Mounting the real shell — router, theme and providers — for widget tests.
///
/// Shared so the routing and nav-bubble suites cannot drift into testing two
/// slightly different apps.

/// Paths shaped like a real vault, so the browser has folders to walk.
const vaultPaths = [
  'Welcome.md',
  'Daily/2026-08-05.md',
  'Daily/2026-08-04.md',
  'Projects/Storm/Design.md',
  'Projects/Ideas.md',
];

/// A container wired to a [FakeServer], with the engine never `start()`ed so
/// no reconnect timer is left pending when the test ends.
/// [settings] replaces the default fake wholesale, for tests that need a state
/// [configured] cannot express — a paired device with no session, say. The
/// server fakes are still wired, so a redirect that lands on the dashboard
/// does not leave a real sync engine's timer running.
///
/// [agentClient] mounts the shell as the server's owner, with it answering
/// every `/v1/agent/*` call. Absent by default, so every other suite sees
/// exactly the app a member does — and makes no agent request at all.
ProviderContainer shellContainer({
  bool configured = true,
  Settings? settings,
  NavMemory nav = const NavMemory(),
  http.Client? integrationsClient,
  http.Client? credentialsClient,
  http.Client? agentClient,
  Stream<TerminalEvent> Function(String sessionId, int offset, bool snapshot)?
  terminalStream,
  AgentEventsOpen? agentEvents,
  OAuthLinks? oauthLinks,
  KeepAliveBudget keepAlive = harnessKeepAlive,
  // Opt in with `fakeDeviceId`/`fakeDeviceSecret` for a test that needs a
  // real paired device (desktopNotifierProvider and friends) — the default
  // stays the legacy, device-less install `router_test.dart` guards.
  String deviceId = '',
  String deviceSecret = '',
  // The compiled default (`flutter test` passes no `--dart-define`), so a
  // suite that wants the stable branch overrides this explicitly.
  StormChannel channel = StormChannel.latest,
  // 161-8: the real provider is gated on the actual host OS
  // (`Platform.isAndroid`), which is never true under `flutter test` —
  // a suite that wants to drive "This device" Android's own states
  // injects a controller built on a fake backend instead. `null` (the
  // default) keeps every other suite exactly as it already was.
  UnifiedPushController? unifiedPush,
}) {
  final cache = CacheDb(NativeDatabase.memory());
  final server = FakeServer();

  var n = 0;
  for (final path in vaultPaths) {
    final id = 'n${n++}';
    server.notes[id] = ServerNote(
      id: id,
      path: path,
      content: '# ${path.split('/').last}\n\nbody\n',
      version: 1,
    );
  }

  final api = StormApi(
    baseUrl: 'http://test',
    token: 't',
    client: server.client,
  );
  final container = ProviderContainer(
    overrides: [
      cacheProvider.overrideWithValue(cache),
      // `apiProvider` derives from this, so overriding the connection covers
      // both — and an unconfigured install is one with no connection at all,
      // which is what `null` says.
      connectionProvider.overrideWithValue(
        configured ? StormConnection.direct(api: api) : null,
      ),
      // The engine follows the active vault exactly as it does in the app, so
      // a test that switches vaults exercises the real teardown.
      syncEngineProvider.overrideWith(
        (ref) => SyncEngine(
          connection: StormConnection.direct(api: api),
          cache: cache,
          vaultId: ref.watch(activeVaultProvider),
        ),
      ),
      settingsProvider.overrideWith(
        () => settings == null
            ? FakeSettings(
                configured,
                nav: nav,
                deviceId: deviceId,
                deviceSecret: deviceSecret,
              )
            : FixedSettings(settings),
      ),
      // Widget tests have no platform package info; keep Client settings
      // deterministic and free of MissingPluginException noise.
      clientVersionProvider.overrideWith((ref) async => '0.0.0-test'),
      stormChannelProvider.overrideWithValue(channel),
      // Null without a client, rather than the default built from the fake
      // settings, so no suite can reach a real agent request by accident.
      agentApiFactoryProvider.overrideWithValue(
        agentClient == null
            ? null
            : () => AgentApi(
                baseUrl: 'http://test',
                token: 't',
                client: agentClient,
              ),
      ),
      // A terminal stream that stays open and says nothing, unless the test
      // scripts one: most tests assert on the chrome around a session, not
      // on a live PTY.
      integrationsApiFactoryProvider.overrideWithValue(
        integrationsClient == null
            ? null
            : () => IntegrationsApi(
                baseUrl: 'http://test',
                token: 't',
                client: integrationsClient,
              ),
      ),
      claudeLoginApiFactoryProvider.overrideWithValue(null),
      credentialsApiFactoryProvider.overrideWithValue(
        credentialsClient == null
            ? null
            : () => CredentialsApi(
                baseUrl: 'http://test',
                token: 't',
                client: credentialsClient,
              ),
      ),
      // No suite exercises the feedback toggle through the shell yet — null
      // keeps it off the real connection, like `agentApiFactoryProvider`
      // above.
      feedbackApiFactoryProvider.overrideWithValue(null),
      terminalStreamFactoryProvider.overrideWithValue(
        terminalStream ?? (_, _, _) => StreamController<TerminalEvent>().stream,
      ),
      sessionKeepAliveBudgetProvider.overrideWithValue(keepAlive),
      // No pushed status unless the test scripts it: lists poll, as against
      // a server before decision 154.
      agentEventsTransportProvider.overrideWithValue(agentEvents),
      // Detached, so no suite reaches the native link channel.
      oauthLinksProvider.overrideWithValue(oauthLinks ?? OAuthLinks.detached()),
      // No suite browses the real network; LAN discovery has its own tests.
      lanBrowserFactoryProvider.overrideWithValue(FakeLanBrowser.new),
      oauthSupportedProvider.overrideWithValue(true),
      unifiedPushControllerProvider.overrideWithValue(unifiedPush),
    ],
  );
  _servers[container] = server;
  return container;
}

/// The phone's budget with no grace or expiry, so a test ends with no keep-
/// alive timer pending: a hidden session's stream closes at once.
const harnessKeepAlive = KeepAliveBudget(
  hidden: 3,
  bytes: 48 << 20,
  ttl: null,
  grace: Duration.zero,
);

/// The fake server behind a container, for asserting what actually reached it.
final _servers = <ProviderContainer, FakeServer>{};

FakeServer serverOf(ProviderContainer c) => _servers[c]!;

Future<void> pumpShell(
  WidgetTester tester,
  ProviderContainer c, {
  Size size = const Size(411, 900),
  double keyboard = 0,
  ThemeData? theme,
}) async {
  tester.view.physicalSize = size;
  tester.view.devicePixelRatio = 1.0;
  // Driven through the view rather than a wrapping MediaQuery, because
  // MaterialApp builds its own from the view and would overwrite ours.
  tester.view.viewInsets = FakeViewPadding(bottom: keyboard);
  addTearDown(tester.view.reset);

  await tester.pumpWidget(
    UncontrolledProviderScope(
      container: c,
      child: MaterialApp.router(
        theme: theme ?? StormTheme.dark(),
        routerConfig: c.read(routerProvider),
        scaffoldMessengerKey: rootMessengerKey,
      ),
    ),
  );
  await tester.pumpAndSettle();
}

/// [pumpShell] for a screen that never settles (a running animation): the
/// app is mounted and given time to load instead.
Future<void> pumpShellFrames(
  WidgetTester tester,
  ProviderContainer c, {
  Size size = const Size(411, 900),
}) async {
  tester.view.physicalSize = size;
  tester.view.devicePixelRatio = 1.0;
  addTearDown(tester.view.reset);
  await tester.pumpWidget(
    UncontrolledProviderScope(
      container: c,
      child: MaterialApp.router(
        theme: StormTheme.dark(),
        routerConfig: c.read(routerProvider),
        scaffoldMessengerKey: rootMessengerKey,
      ),
    ),
  );
  for (var i = 0; i < 20; i++) {
    await tester.pump(const Duration(milliseconds: 50));
  }
}

/// Unmount before disposing, so nothing rebuilds against a dead container.
Future<void> disposeShell(WidgetTester tester, ProviderContainer c) async {
  await tester.pumpWidget(const SizedBox());
  c.dispose();
  _servers.remove(c);
}

NoteMeta noteMeta(String path) => NoteMeta(
  id: path,
  path: path,
  title: '',
  version: 1,
  modified: '2026-08-05T10:00:00Z',
  size: 0,
);

/// Settings without SharedPreferences, so the router's redirect can be driven
/// directly.
/// A [FakeSettings]/[shellContainer] device id/secret for a test that
/// specifically wants a *paired* device rather than the default legacy
/// (pre-auth, shared-token) install `router_test.dart`'s "a legacy token
/// install" guards — `desktopNotifierProvider` and anything else keyed
/// on "this device" need a real one to resolve at all (review item G's
/// follow-up, decision 161).
const fakeDeviceId = 'dev_test';
const fakeDeviceSecret = 'sec_test';

class FakeSettings extends SettingsNotifier {
  FakeSettings(
    this.configured, {
    this.activeVault = FakeServer.primaryVault,
    this.nav = const NavMemory(),
    this.deviceId = '',
    this.deviceSecret = '',
  });

  final bool configured;
  final NavMemory nav;
  final String deviceId;
  final String deviceSecret;

  /// Which vault starts active, as the real app persists it across launches.
  final String activeVault;

  @override
  Future<Settings> build() async => configured
      ? Settings(
          baseUrl: 'http://test',
          // Configured means *signed in* since the cutover — there is no
          // shared token that could stand in for a session any more.
          accessToken: 'sta_test',
          deviceId: deviceId,
          deviceSecret: deviceSecret,
          theme: ThemeChoice.initial,
          activeVault: activeVault,
          nav: nav,
        )
      : const Settings();

  @override
  Future<void> save(Settings next) async => state = AsyncData(next);
}

/// Opens a vault's browser and waits for `VaultGate` to accept it.
///
/// Navigating is not enough on its own: the gate holds a spinner for one frame
/// while the route's vault becomes active, and anything asserted before that
/// would be asserting against the previous vault.
Future<void> openVault(
  WidgetTester tester,
  ProviderContainer c, {
  String vaultId = FakeServer.primaryVault,
}) async {
  c.read(routerProvider).go(Routes.browse(vaultId));
  await tester.pumpAndSettle();
}

/// Notes open in Read Mode; tests that drive the source editor need Edit first.
Future<void> enterEditMode(WidgetTester tester) async {
  await tester.tap(find.byKey(const Key('mode-edit')));
  await tester.pumpAndSettle();
}

/// A notifier that just holds the settings it was handed.
///
/// `FakeSettings` only knows "configured or not"; auth needs states between
/// those two — paired without a session, a legacy token with no device.
class FixedSettings extends SettingsNotifier {
  FixedSettings(this.value);

  final Settings value;

  @override
  Future<Settings> build() async => value;

  @override
  Future<void> save(Settings next) async => state = AsyncData(next);
}
