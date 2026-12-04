/// The pieces every settings page is built from (handoff §5.2, §5.3).
library;

import 'package:flutter/material.dart';
import 'package:go_router/go_router.dart';

import '../../router.dart';
import '../breakpoints.dart';
import '../panels.dart' show MonoTag;
import '../shell/storm_scaffold.dart';
import '../shell/app_bar.dart' show pageTopInset;
import '../tokens.dart';
import '../widgets.dart' show ReadingMeasure;

/// A page's frame: the whole pane beside the navigation at desk width, the
/// intro held to a reading measure; on a phone, a pushed screen under the
/// corner bubbles with "‹ Settings" first.
class SettingsPage extends StatelessWidget {
  const SettingsPage({
    super.key,
    required this.title,
    required this.intro,
    required this.children,
    this.beta = false,
    this.action,
  });

  final String title;
  final String intro;
  final List<Widget> children;

  /// Shows [BetaTag] beside the title.
  final bool beta;

  /// The page's own action, at the title's right.
  final Widget? action;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final wide = context.isExpanded;
    final body = Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        if (!wide) ...[const _BackToSettings(), SizedBox(height: t.sp * 2)],
        Row(
          spacing: t.sp * 1.25,
          children: [
            Flexible(
              fit: action == null ? FlexFit.loose : FlexFit.tight,
              child: Text(
                title,
                style: TextStyle(
                  fontFamily: StormTokens.sansFamily,
                  fontSize: t.titleSize,
                  fontWeight: FontWeight.w600,
                  color: t.text,
                  height: 1.2,
                ),
              ),
            ),
            if (beta) const BetaTag(),
            ?action,
          ],
        ),
        SizedBox(height: t.sp * 1.25),
        ReadingMeasure(
          child: Text(
            intro,
            style: TextStyle(
              fontFamily: StormTokens.sansFamily,
              fontSize: t.uiSize,
              color: t.text2,
              height: 1.5,
            ),
          ),
        ),
        SizedBox(height: wide ? t.sp * 2.25 : t.sp * 2),
        ...children,
      ],
    );

    if (!wide) {
      return StormScaffold(
        showNav: false,
        child: ListView(
          padding: EdgeInsets.fromLTRB(
            StormChrome.contentInset(context),
            0,
            StormChrome.contentInset(context),
            t.sp * 7.5,
          ),
          children: [body],
        ),
      );
    }
    return Material(
      color: t.bg,
      child: ListView(
        padding: EdgeInsets.fromLTRB(
          t.sp * 5,
          pageTopInset(t),
          t.sp * 5,
          t.sp * 7.5,
        ),
        children: [body],
      ),
    );
  }
}

class _BackToSettings extends StatelessWidget {
  const _BackToSettings();

  @override
  Widget build(BuildContext context) => Align(
    alignment: Alignment.centerLeft,
    child: TextAction(
      key: const Key('settings-back'),
      label: '‹ Settings',
      accent: true,
      large: true,
      onTap: () =>
          context.canPop() ? context.pop() : context.go(Routes.settings),
    ),
  );
}

/// Mono 11, uppercase, `text3` (handoff §7.2).
class GroupLabel extends StatelessWidget {
  const GroupLabel(this.text, {super.key, this.top = 0, this.bottom});

  final String text;
  final double top;
  final double? bottom;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Padding(
      padding: EdgeInsets.only(top: top, bottom: bottom ?? t.sp * 0.5),
      child: Text(
        text.toUpperCase(),
        style: TextStyle(
          fontFamily: StormTokens.monoFamily,
          fontSize: t.labelSize,
          letterSpacing: t.labelSize * 0.08,
          color: t.text3,
        ),
      ),
    );
  }
}

/// A plain hairline inside a settings page's own column — between a
/// sub-group's rows and what follows, where [SettingsRow]'s own
/// `divider` (one row's bottom edge) doesn't apply. Vertical spacing is
/// the caller's (a `SizedBox` either side, as every other row-group
/// boundary on these pages already uses).
class SettingsDivider extends StatelessWidget {
  const SettingsDivider({super.key});

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Container(height: t.bw, color: t.border);
  }
}

/// 13 `text2`, or `accent` for navigation, or `danger`.
class TextAction extends StatelessWidget {
  const TextAction({
    super.key,
    required this.label,
    required this.onTap,
    this.accent = false,
    this.danger = false,
    this.large = false,
  });

  final String label;
  final VoidCallback? onTap;
  final bool accent;
  final bool danger;
  final bool large;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final color = danger
        ? t.danger
        : accent
        ? t.accent
        : t.text2;
    return Semantics(
      button: true,
      label: label,
      onTap: onTap,
      excludeSemantics: true,
      child: InkWell(
        onTap: onTap,
        borderRadius: BorderRadius.circular(t.rControl * 0.6),
        child: Padding(
          padding: EdgeInsets.symmetric(vertical: t.sp * 0.25),
          child: Text(
            label,
            style: TextStyle(
              fontFamily: StormTokens.sansFamily,
              fontSize: large ? t.uiSize : t.codeSize,
              color: onTap == null ? t.text3 : color,
            ),
          ),
        ),
      ),
    );
  }
}

/// Text actions side by side, as on a vault or host row.
/// One item in a settings list that is more than a row: a mono [title] with
/// optional [badges], stacked [details], then [actions], closed by a divider.
class SettingsItemTile extends StatelessWidget {
  const SettingsItemTile({
    super.key,
    required this.title,
    this.badges,
    this.details = const [],
    this.actions = const [],
  });

  final String title;
  final Widget? badges;
  final List<Widget> details;
  final List<Widget> actions;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Padding(
      padding: EdgeInsets.only(top: t.sp * 1.5),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        spacing: t.sp * 0.5,
        children: [
          Wrap(
            spacing: t.sp * 1.5,
            runSpacing: t.sp * 0.5,
            crossAxisAlignment: WrapCrossAlignment.center,
            children: [
              Text(
                title,
                style: TextStyle(
                  fontFamily: StormTokens.monoFamily,
                  fontSize: t.uiSize,
                  color: t.text,
                ),
              ),
              ?badges,
            ],
          ),
          ...details,
          if (actions.isNotEmpty)
            Padding(
              padding: EdgeInsets.only(top: t.sp * 0.5),
              child: Wrap(
                spacing: t.sp * 1.5,
                runSpacing: t.sp * 0.5,
                children: actions,
              ),
            ),
          SizedBox(height: t.sp),
          const SettingsDivider(),
        ],
      ),
    );
  }
}

class RowActions extends StatelessWidget {
  const RowActions({super.key, required this.children});

  final List<Widget> children;

  @override
  Widget build(BuildContext context) => Row(
    mainAxisSize: MainAxisSize.min,
    spacing: context.tokens.sp * 1.5,
    children: children,
  );
}

/// A value on the right of a row: an address, a version, a fingerprint.
class MonoValue extends StatelessWidget {
  const MonoValue(this.text, {super.key, this.color});

  final String text;
  final Color? color;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Text(
      text,
      maxLines: 1,
      overflow: TextOverflow.ellipsis,
      textAlign: TextAlign.right,
      style: TextStyle(
        fontFamily: StormTokens.monoFamily,
        fontSize: t.labelSize * 1.09,
        color: color ?? t.text2,
      ),
    );
  }
}

/// 13 `text2` prose under a group label or after a list.
class SettingsNote extends StatelessWidget {
  const SettingsNote(this.text, {super.key, this.small = false});

  final String text;

  /// The 12 `text3` footnote size.
  final bool small;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Text(
      text,
      style: TextStyle(
        fontFamily: StormTokens.sansFamily,
        fontSize: small ? t.labelSize * 1.09 : t.codeSize,
        color: small ? t.text3 : t.text2,
        height: 1.5,
      ),
    );
  }
}

/// `surface`, border, `rControl` (handoff §5.3 Integrations).
class InfoBox extends StatelessWidget {
  const InfoBox(this.text, {super.key});

  final String text;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Container(
      padding: EdgeInsets.symmetric(
        horizontal: t.sp * 1.75,
        vertical: t.sp * 1.5,
      ),
      decoration: BoxDecoration(
        color: t.surface,
        borderRadius: BorderRadius.circular(t.rControl),
        border: Border.all(color: t.border, width: t.bw),
      ),
      child: Text(
        text,
        style: TextStyle(
          fontFamily: StormTokens.sansFamily,
          fontSize: t.codeSize,
          color: t.text2,
          height: 1.55,
        ),
      ),
    );
  }
}

/// Loading and failure inside a page, in the page's own voice.
class SettingsMuted extends StatelessWidget {
  const SettingsMuted(this.text, {super.key, this.danger = false});

  final String text;
  final bool danger;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Padding(
      padding: EdgeInsets.symmetric(vertical: t.sp * 1.5),
      child: Text(
        text,
        style: TextStyle(
          fontFamily: StormTokens.sansFamily,
          fontSize: t.uiSize,
          color: danger ? t.danger : t.text3,
        ),
      ),
    );
  }
}

/// The left-aligned button after a list.
class SettingsButtonRow extends StatelessWidget {
  const SettingsButtonRow({super.key, required this.child, this.top});

  final Widget child;
  final double? top;

  @override
  Widget build(BuildContext context) => Padding(
    padding: EdgeInsets.only(top: top ?? context.tokens.sp * 1.5),
    child: Align(alignment: Alignment.centerLeft, child: child),
  );
}

void settingsToast(BuildContext context, String message) =>
    ScaffoldMessenger.of(
      context,
    ).showSnackBar(SnackBar(content: Text(message)));

/// A yes/no question before something that cannot be taken back.
Future<bool> confirmSetting(
  BuildContext context, {
  required String title,
  required String body,
  required String action,
  String cancelLabel = 'Cancel',
  Key? confirmKey,
}) async {
  final ok = await showDialog<bool>(
    context: context,
    builder: (c) => AlertDialog(
      title: Text(title),
      content: Text(body),
      actions: [
        TextButton(
          onPressed: () => Navigator.pop(c, false),
          child: Text(cancelLabel),
        ),
        FilledButton(
          key: confirmKey,
          onPressed: () => Navigator.pop(c, true),
          child: Text(action),
        ),
      ],
    ),
  );
  return ok == true;
}

/// A one-field prompt.
///
/// A `StatefulWidget` so the controller outlives the closing animation;
/// disposing it while the route animates out produced a red screen once.
Future<String?> promptForText(
  BuildContext context, {
  required String title,
  required String hint,
  String initial = '',
  String? label,
  String? help,
  bool obscure = false,
}) => showDialog<String>(
  context: context,
  builder: (_) => _TextDialog(
    title: title,
    hint: hint,
    initial: initial,
    label: label,
    help: help,
    obscure: obscure,
  ),
);

class _TextDialog extends StatefulWidget {
  const _TextDialog({
    required this.title,
    required this.hint,
    required this.initial,
    this.label,
    this.help,
    this.obscure = false,
  });

  final String title;
  final String hint;
  final String initial;
  final String? label;
  final String? help;
  final bool obscure;

  @override
  State<_TextDialog> createState() => _TextDialogState();
}

class _TextDialogState extends State<_TextDialog> {
  late final _controller = TextEditingController(text: widget.initial);

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  void _submit() => Navigator.pop(context, _controller.text);

  @override
  Widget build(BuildContext context) => AlertDialog(
    title: Text(widget.title),
    content: Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        if (widget.help != null) ...[
          Text(widget.help!),
          SizedBox(height: context.tokens.sp * 1.5),
        ],
        TextField(
          key: const Key('prompt-field'),
          controller: _controller,
          autofocus: true,
          obscureText: widget.obscure,
          autocorrect: !widget.obscure,
          enableSuggestions: !widget.obscure,
          decoration: InputDecoration(
            labelText: widget.label,
            hintText: widget.hint,
          ),
          onSubmitted: (_) => _submit(),
        ),
      ],
    ),
    actions: [
      TextButton(
        onPressed: () => Navigator.pop(context),
        child: const Text('Cancel'),
      ),
      FilledButton(
        key: const Key('prompt-ok'),
        onPressed: _submit,
        child: const Text('OK'),
      ),
    ],
  );
}

/// "Beta": a page or feature that still changes, in the small outlined tag
/// used for vault names.
class BetaTag extends StatelessWidget {
  const BetaTag({super.key});

  @override
  Widget build(BuildContext context) => Semantics(
    label: 'Beta',
    excludeSemantics: true,
    child: const MonoTag('Beta'),
  );
}
