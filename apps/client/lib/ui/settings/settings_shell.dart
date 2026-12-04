import 'package:flutter/material.dart';
import 'package:flutter_lucide/flutter_lucide.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:go_router/go_router.dart';

import '../../agent/agents_hosts_screen.dart';
import '../../agent/claude_login_api.dart' show claudeLoginAttentionProvider;
import '../../agent/claude_login_screen.dart';
import '../../agent/credentials_api.dart' show credentialsAttentionProvider;
import '../../agent/credentials_screen.dart';
import '../../agent/integrations_screen.dart';
import '../../agent/notifications_state.dart' show notificationsStateProvider;
import '../../router.dart';
import '../../state/app_state.dart'
    show serverConfigProvider, sidebarCollapsedProvider;
import '../../state/health.dart' show integrationsAttentionProvider;
import '../breakpoints.dart';
import '../controls.dart';
import '../shell/sidebar_frame.dart';
import '../shell/app_bar.dart' show sidebarTopInset;
import '../shell/storm_scaffold.dart';
import '../tokens.dart';
import 'access_page.dart';
import 'advanced_page.dart';
import 'ai_page.dart';
import 'connection_page.dart';
import 'device_page.dart';
import 'health_page.dart';
import 'notifications_page.dart';
import 'settings_widgets.dart';
import 'storage_page.dart';
import 'terminal_page.dart';
import 'vaults_page.dart';

List<SettingsPageInfo> _pagesFor({required bool hideNotifications}) => [
  for (final p in kSettingsPages)
    if (p.id != 'notifications' || !hideNotifications) p,
];

/// Builds with the pages to show, leaving out decision 161's page on a
/// server before it (the inbox 404s) rather than showing an empty one.
/// [NotificationsState.unsupported] only settles once its backfill answers,
/// after this provider's own watch would have already rebuilt — so this
/// also listens to the state object itself, not only its identity.
class _NotificationsAwareNav extends ConsumerWidget {
  const _NotificationsAwareNav({required this.builder});

  final Widget Function(BuildContext, List<SettingsPageInfo>) builder;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final notifications = ref.watch(notificationsStateProvider);
    if (notifications == null) {
      return builder(context, _pagesFor(hideNotifications: false));
    }
    return ListenableBuilder(
      listenable: notifications,
      builder: (context, _) => builder(
        context,
        _pagesFor(hideNotifications: notifications.unsupported),
      ),
    );
  }
}

/// One settings page (handoff §5.1). [storm] pages sit under the STORM label.
class SettingsPageInfo {
  const SettingsPageInfo(this.id, this.label, {this.storm = false});

  final String id;
  final String label;
  final bool storm;
}

const kSettingsPages = [
  SettingsPageInfo('device', 'This device'),
  SettingsPageInfo('terminal', 'Terminal'),
  SettingsPageInfo('access', 'Devices & access'),
  SettingsPageInfo('vaults', 'Vaults', storm: true),
  SettingsPageInfo('ai', 'AI access', storm: true),
  // One page for hosts and their agents (153-7); `agents` redirects here.
  SettingsPageInfo('hosts', 'Agents & hosts', storm: true),
  SettingsPageInfo('notifications', 'Notifications', storm: true),
  SettingsPageInfo('integrations', 'Integrations', storm: true),
  SettingsPageInfo('claude-login', 'Claude login', storm: true),
  SettingsPageInfo('credentials', 'Credentials', storm: true),
  SettingsPageInfo('storage', 'Storage', storm: true),
  SettingsPageInfo('connection', 'Connection', storm: true),
  SettingsPageInfo('advanced', 'Advanced', storm: true),
  SettingsPageInfo('health', 'About & health'),
];

bool isSettingsPage(String id) => kSettingsPages.any((p) => p.id == id);

Widget settingsPageFor(String id) =>
    _FreshConfig(key: ValueKey(id), child: _pageFor(id));

Widget _pageFor(String id) => switch (id) {
  'terminal' => const TerminalPage(),
  'access' => const AccessPage(),
  'vaults' => const VaultsPage(),
  'ai' => const AiPage(),
  'integrations' => const IntegrationsScreen(),
  'claude-login' => const ClaudeLoginScreen(),
  'credentials' => const CredentialsScreen(),
  'hosts' => const AgentsHostsScreen(),
  'notifications' => const NotificationsPage(),
  'storage' => const StoragePage(),
  'connection' => const ConnectionPage(),
  'advanced' => const AdvancedPage(),
  'health' => const HealthPage(),
  _ => const DevicePage(),
};

/// Re-reads the server's settings each time a page opens: another device
/// may have changed them since this one last asked.
class _FreshConfig extends ConsumerStatefulWidget {
  const _FreshConfig({super.key, required this.child});

  final Widget child;

  @override
  ConsumerState<_FreshConfig> createState() => _FreshConfigState();
}

class _FreshConfigState extends ConsumerState<_FreshConfig> {
  @override
  void initState() {
    super.initState();
    Future.microtask(() {
      if (mounted) ref.invalidate(serverConfigProvider);
    });
  }

  @override
  Widget build(BuildContext context) => widget.child;
}

/// The danger dot beside a page that needs the owner: a connection to fix,
/// or a Claude login expiring, expired or unreadable.
class _AttentionDot extends ConsumerWidget {
  const _AttentionDot(this.page);

  final String page;

  static bool has(String page) =>
      page == 'integrations' || page == 'claude-login' || page == 'credentials';

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final t = context.tokens;
    final on = switch (page) {
      'integrations' => ref.watch(integrationsAttentionProvider),
      'credentials' => ref.watch(credentialsAttentionProvider),
      _ => ref.watch(claudeLoginAttentionProvider),
    };
    if (!on) return const SizedBox();
    return Container(
      key: Key('$page-attention'),
      width: t.sp * 0.75,
      height: t.sp * 0.75,
      decoration: BoxDecoration(shape: BoxShape.circle, color: t.danger),
    );
  }
}

/// Settings navigation beside the page at desk width; on a phone the list
/// and each page are separate screens.
class SettingsShell extends ConsumerWidget {
  const SettingsShell({super.key, required this.page, required this.child});

  final String? page;
  final Widget child;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    if (!context.isExpanded) return child;
    final selected = page ?? 'device';
    final collapsed = ref.watch(sidebarCollapsedProvider);
    return Row(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        if (!collapsed)
          SidebarFrame(
            body: SettingsNav(
              selected: selected,
              onOpen: (id) => context.go(Routes.settingsPage(id)),
            ),
          ),
        Expanded(
          child: PaneSemantics(
            child: page == null ? settingsPageFor(selected) : child,
          ),
        ),
      ],
    );
  }
}

class SettingsNav extends StatelessWidget {
  const SettingsNav({super.key, required this.selected, required this.onOpen});

  final String? selected;
  final ValueChanged<String> onOpen;

  @override
  Widget build(BuildContext context) => _NotificationsAwareNav(
    builder: (context, pages) =>
        _SettingsNavBody(selected: selected, onOpen: onOpen, pages: pages),
  );
}

class _SettingsNavBody extends StatelessWidget {
  const _SettingsNavBody({
    required this.selected,
    required this.onOpen,
    required this.pages,
  });

  final String? selected;
  final ValueChanged<String> onOpen;
  final List<SettingsPageInfo> pages;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    Widget item(SettingsPageInfo p) {
      final on = p.id == selected;
      return Material(
        color: on ? t.surface2 : Colors.transparent,
        borderRadius: BorderRadius.circular(t.rControl),
        child: InkWell(
          key: Key('settings-nav-${p.id}'),
          borderRadius: BorderRadius.circular(t.rControl),
          onTap: () => onOpen(p.id),
          child: Padding(
            padding: EdgeInsets.symmetric(
              horizontal: t.sp * 1.25,
              vertical: t.sp * 0.875,
            ),
            child: Row(
              children: [
                Expanded(
                  child: Text(
                    p.label,
                    style: TextStyle(
                      fontFamily: StormTokens.sansFamily,
                      fontSize: t.codeSize,
                      color: on ? t.text : t.text2,
                    ),
                  ),
                ),
                if (_AttentionDot.has(p.id)) _AttentionDot(p.id),
              ],
            ),
          ),
        ),
      );
    }

    return ListView(
      padding: EdgeInsets.fromLTRB(
        t.sp * 1.5,
        sidebarTopInset(t),
        t.sp * 1.5,
        t.sp,
      ),
      children: [
        // The heading is a row's height, as the Agents sidebar's is, so the
        // two titles sit on one line.
        Padding(
          padding: EdgeInsets.fromLTRB(
            t.sp * 1.25,
            t.sp * 0.75,
            0,
            t.sp * 0.75,
          ),
          child: Text(
            'Settings',
            style: TextStyle(
              fontFamily: StormTokens.sansFamily,
              fontSize: t.uiSize,
              fontWeight: FontWeight.w600,
              color: t.text,
            ),
          ),
        ),
        for (final p in pages.where((p) => !p.storm && p.id != 'health'))
          item(p),
        Padding(
          padding: EdgeInsets.fromLTRB(t.sp * 1.25, t.sp * 2, 0, t.sp * 0.75),
          child: const GroupLabel('Storm', bottom: 0),
        ),
        for (final p in pages.where((p) => p.storm)) item(p),
        item(pages.last),
      ],
    );
  }
}

/// The phone's settings list, reached from the right corner bubble.
class SettingsListScreen extends StatelessWidget {
  const SettingsListScreen({super.key});

  @override
  Widget build(BuildContext context) => _NotificationsAwareNav(
    builder: (context, pages) => _SettingsListBody(pages: pages),
  );
}

class _SettingsListBody extends StatelessWidget {
  const _SettingsListBody({required this.pages});

  final List<SettingsPageInfo> pages;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    Widget row(SettingsPageInfo p) => SettingsRow(
      key: Key('settings-row-${p.id}'),
      label: p.label,
      large: true,
      trailing: Row(
        mainAxisSize: MainAxisSize.min,
        spacing: t.sp,
        children: [
          if (_AttentionDot.has(p.id)) _AttentionDot(p.id),
          Icon(LucideIcons.chevron_right, size: t.uiSize, color: t.text3),
        ],
      ),
      onTap: () => context.push(Routes.settingsPage(p.id)),
    );

    return StormScaffold(
      showNav: false,
      child: ListView(
        padding: EdgeInsets.symmetric(
          horizontal: StormChrome.contentInset(context),
        ),
        children: [
          Text(
            'Settings',
            style: TextStyle(
              fontFamily: StormTokens.sansFamily,
              fontSize: t.titleSize,
              fontWeight: FontWeight.w600,
              color: t.text,
            ),
          ),
          SizedBox(height: t.sp),
          for (final p in pages.where((p) => !p.storm && p.id != 'health'))
            row(p),
          GroupLabel('Storm', top: t.sp * 3),
          for (final p in pages.where((p) => p.storm)) row(p),
          row(pages.last),
        ],
      ),
    );
  }
}
