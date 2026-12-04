/// The shared widgets every screen is assembled from.
///
/// Each one reads its size, colour and radius from [StormTokens] and decides
/// nothing for itself — a change to a token input moves every screen together.
/// The `/gallery` route renders the whole set in all three themes at once.
library;

import 'package:flutter/material.dart';
import 'package:flutter_lucide/flutter_lucide.dart';
import 'package:flutter/services.dart'
    show LogicalKeyboardKey, TextInputFormatter;

import '../api/storm_connection.dart';
import 'clipboard_copy.dart';
import 'controls.dart' show StormButton;
import 'icons.dart';
import 'tokens.dart';

/// Synced, syncing, offline, or untrusted.
///
/// One dot, one meaning, everywhere it appears — green is synced and nothing
/// else, grey is offline and inactive, amber is work in progress, and red is
/// a server that answered without proving who it is.
class StatusDot extends StatelessWidget {
  const StatusDot({super.key, required this.status, this.size = 8, this.ring});

  final DotStatus status;
  final double size;

  /// The ground to punch the dot out of where it overlaps something — the
  /// vault bubble's corner. Null everywhere the dot sits in open space.
  final Color? ring;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Container(
      width: size,
      height: size,
      decoration: BoxDecoration(
        shape: BoxShape.circle,
        color: switch (status) {
          DotStatus.synced => t.green,
          DotStatus.syncing => t.amber,
          DotStatus.offline || DotStatus.serverOffline => t.text3,
          DotStatus.untrusted => t.danger,
          DotStatus.relayed => t.accent,
        },
        border: ring == null
            ? null
            : Border.all(color: ring!, width: t.bw * 1.5),
      ),
    );
  }
}

/// Dark ink for anything sitting on an accent tile.
///
/// The tile is always a light colour whatever the theme, so this does not
/// re-derive per preset — and the accent test measures this exact pairing.
const kTileInk = Color(0xFF1A1626);

enum DotStatus { synced, syncing, offline, serverOffline, untrusted, relayed }

/// The one place the engine's three flags become a dot, so the vault bubble,
/// the vault card and the popover cannot disagree about what "synced" is.
///
/// Takes an optional [tier] to distinguish direct vs relayed connections.
/// When [tier] is not `CandidateTier.direct`, returns [DotStatus.relayed]
/// instead of [DotStatus.synced] so the UI can show the transport difference.
DotStatus dotStatusFor({
  required bool online,
  required bool syncing,
  required int pending,
  bool identityFailed = false,
  CandidateTier? tier,
  ConnectionStatus? connection,
}) {
  // Outranks offline: a server that failed the challenge is reachable, and
  // reporting that as "offline" would tell the user to check their wifi when
  // the actual answer is that something is answering for their server.
  if (identityFailed) return DotStatus.untrusted;
  // Same grey as offline — nothing syncs either way — but a different line:
  // a relay answered for the server, so the user's network is not the problem.
  if (!online) {
    return connection == ConnectionStatus.serverOffline
        ? DotStatus.serverOffline
        : DotStatus.offline;
  }
  if (syncing || pending > 0) return DotStatus.syncing;
  if (tier != null && tier != CandidateTier.direct) return DotStatus.relayed;
  return DotStatus.synced;
}

/// A tag, as it appears inline in a note and in the tag browser.
///
/// Amber on amber-soft, and deliberately about 26px tall rather than a 48px tap
/// target: tags sit *inside* prose, and a control-sized chip there would break
/// the line rhythm. Where one needs to be tappable the hit area is expanded
/// around it rather than the chip being grown.
class TagChip extends StatelessWidget {
  const TagChip({super.key, required this.label, this.onTap});

  final String label;
  final VoidCallback? onTap;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final chip = Container(
      padding: EdgeInsets.symmetric(horizontal: t.sp, vertical: t.sp * 0.25),
      decoration: BoxDecoration(
        color: t.amberSoft,
        borderRadius: BorderRadius.circular(999),
      ),
      child: Text(
        label,
        style: TextStyle(
          fontFamily: StormTokens.monoFamily,
          fontSize: t.labelSize,
          color: t.amber,
          height: 1.3,
        ),
      ),
    );
    if (onTap == null) return chip;
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(999),
      child: chip,
    );
  }
}

/// A frontmatter key, in the properties list.
///
/// Mono, because a key is an identifier the user typed and will grep for — the
/// same reason paths and version numbers are mono throughout.
class KeyChip extends StatelessWidget {
  const KeyChip({super.key, required this.label});

  final String label;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Container(
      padding: EdgeInsets.symmetric(horizontal: t.sp, vertical: t.sp * 0.35),
      decoration: BoxDecoration(
        color: t.surface2,
        borderRadius: BorderRadius.circular(t.rControl * 0.6),
      ),
      child: Text(
        label,
        style: TextStyle(
          fontFamily: StormTokens.monoFamily,
          fontSize: t.labelSize,
          color: t.text2,
          height: 1.3,
        ),
      ),
    );
  }
}

/// Where a note is in its save cycle.
///
/// Mono and colour-coded, because it is read at a glance and never actually
/// *read*: green means the server has it, amber means it is waiting, danger
/// means it did not go.
class SaveStateLabel extends StatelessWidget {
  const SaveStateLabel({super.key, required this.label, required this.tone});

  final String label;
  final SaveTone tone;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Text(
      label,
      style: TextStyle(
        fontFamily: StormTokens.monoFamily,
        fontSize: t.labelSize,
        color: switch (tone) {
          SaveTone.good => t.green,
          SaveTone.working => t.text3,
          SaveTone.waiting => t.amber,
          SaveTone.bad => t.danger,
        },
      ),
    );
  }
}

enum SaveTone { good, working, waiting, bad }

/// The product mark.
///
/// **The mint ground is fixed brand colour and does not re-theme.** It is the
/// one surface in the app the token layer deliberately cannot reach: a mark
/// that changes colour with the theme stops being a mark. The asset already
/// ships for the launcher icon, so this is the same image the OS shows.
class BrandMark extends StatelessWidget {
  const BrandMark({super.key, this.size = 28, this.withWordmark = false});

  final double size;
  final bool withWordmark;

  /// Fixed. Not a token, and not derived.
  static const groundColor = Color(0xFF96F2D7);

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final mark = ClipRRect(
      borderRadius: BorderRadius.circular(size * 0.28),
      child: Image.asset(
        'assets/icon/storm_icon_full.png',
        width: size,
        height: size,
        fit: BoxFit.cover,
      ),
    );
    if (!withWordmark) return mark;

    return Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        mark,
        SizedBox(width: t.sp),
        Text(
          'STORM',
          style: TextStyle(
            fontFamily: StormTokens.sansFamily,
            fontSize: t.labelSize,
            fontWeight: FontWeight.w600,
            letterSpacing: 1.6,
            color: t.text2,
          ),
        ),
      ],
    );
  }
}

/// A section label — `RECENTLY OPENED`, `VAULTS`, `PROPERTIES`.
///
/// Uppercase and tracked rather than a heading, so it groups without competing
/// with the content under it.
class SectionLabel extends StatelessWidget {
  const SectionLabel(this.text, {super.key});

  final String text;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Text(
      text.toUpperCase(),
      style: TextStyle(
        fontFamily: StormTokens.monoFamily,
        fontSize: t.labelSize,
        letterSpacing: t.labelSize * 0.08,
        color: t.text3,
      ),
    );
  }
}

/// A small pill count, on a card's corner or beside a rail icon — `NeedsYou`
/// (decision 153e) and the notification bell's unread count (decision 161)
/// are both this, in their own colour.
class CountBadge extends StatelessWidget {
  const CountBadge({
    super.key,
    required this.count,
    required this.color,
    this.small = false,
  });

  final int count;
  final Color color;

  /// The bell's own cap: "9+" at a tighter size, rather than "99+" at the
  /// card-corner size — a badge that small cannot hold three digits.
  final bool small;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final side = small ? t.sp * 1.625 : t.sp * 2.125;
    final cap = small ? 9 : 99;
    return IgnorePointer(
      child: Container(
        constraints: BoxConstraints(minWidth: side),
        height: side,
        padding: EdgeInsets.symmetric(horizontal: t.sp * 0.4),
        alignment: Alignment.center,
        decoration: BoxDecoration(
          color: color,
          borderRadius: BorderRadius.circular(999),
        ),
        child: Text(
          count > cap ? '$cap+' : '$count',
          style: TextStyle(
            fontFamily: StormTokens.monoFamily,
            fontSize: small ? t.labelSize * 0.85 : t.labelSize,
            height: 1,
            fontWeight: FontWeight.w600,
            color: t.onAccent,
          ),
        ),
      ),
    );
  }
}

/// A round icon button with a [CountBadge] on its corner, none at 0 —
/// the app bar's bell (decision 161) and anything else that is an icon
/// opening something with an unread count.
class IconBadgeButton extends StatelessWidget {
  const IconBadgeButton({
    super.key,
    required this.icon,
    required this.tooltip,
    required this.onTap,
    this.count = 0,
    this.badgeColor,
    this.dimension,
    this.anchorKey,
    this.smallBadge = false,
  });

  final IconData icon;
  final String tooltip;
  final VoidCallback onTap;

  /// A [CountBadge] on the corner; none at 0.
  final int count;

  /// `danger` by default.
  final Color? badgeColor;
  final double? dimension;

  /// The bell's "9+" variant (decision 161's redesign) rather than the
  /// card-corner "99+" one.
  final bool smallBadge;

  /// So a caller can anchor a popover to this button.
  final Key? anchorKey;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final side = dimension ?? t.sp * 3.5;
    final spoken = count == 0 ? tooltip : '$tooltip, $count unread';
    return Semantics(
      button: true,
      label: spoken,
      onTap: onTap,
      excludeSemantics: true,
      child: InkWell(
        borderRadius: BorderRadius.circular(t.rControl),
        onTap: onTap,
        child: SizedBox.square(
          key: anchorKey,
          dimension: side,
          child: Stack(
            clipBehavior: Clip.none,
            children: [
              Center(
                child: Icon(icon, size: t.uiSize, color: t.text2),
              ),
              if (count > 0)
                Positioned(
                  top: -t.sp * 0.25,
                  right: -t.sp * 0.375,
                  child: CountBadge(
                    count: count,
                    color: badgeColor ?? t.danger,
                    small: smallBadge,
                  ),
                ),
            ],
          ),
        ),
      ),
    );
  }
}

/// A list row with an unread dot (filled when [unread], hollow otherwise),
/// [child] as its content, and [onTap] (none disables the row). The
/// inbox's own rows (decision 161) are this; any list of notices or events
/// with a read/unread state should be too, rather than a one-off
/// `Container`-and-dot.
class UnreadRow extends StatelessWidget {
  const UnreadRow({
    super.key,
    required this.unread,
    required this.child,
    this.onTap,
  });

  final bool unread;
  final Widget child;
  final VoidCallback? onTap;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final row = Padding(
      padding: EdgeInsets.symmetric(
        horizontal: t.sp * 0.75,
        vertical: t.sp * 0.875,
      ),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Padding(
            padding: EdgeInsets.only(top: t.sp * 0.375),
            child: Semantics(
              label: unread ? 'Unread' : null,
              child: Container(
                width: t.sp * 0.75,
                height: t.sp * 0.75,
                decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  color: unread ? t.accent : Colors.transparent,
                  border: unread
                      ? null
                      : Border.all(color: t.border, width: t.bw),
                ),
              ),
            ),
          ),
          SizedBox(width: t.sp * 0.75),
          Expanded(child: child),
        ],
      ),
    );
    return onTap == null ? row : InkWell(onTap: onTap, child: row);
  }
}

/// A small tinted circle around an icon, or a custom glyph in place of one
/// — the inbox's own leading mark for what a notice is (decision 161's
/// redesign): a question for needs you, danger for an error, and so on,
/// each kind its own colour. Any other list of typed, iconable things
/// should reuse this rather than a one-off tinted `Container`.
class KindBadge extends StatelessWidget {
  const KindBadge({
    super.key,
    this.icon,
    this.glyph,
    required this.color,
    this.size,
  }) : assert(icon != null || glyph != null, 'needs an icon or a glyph');

  /// Drawn in [color]; ignored when [glyph] is given.
  final IconData? icon;

  /// A custom mark — a provider's own glyph — already coloured by its
  /// caller, drawn in place of [icon].
  final Widget? glyph;
  final Color color;
  final double? size;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final side = size ?? t.sp * 4;
    return Container(
      width: side,
      height: side,
      alignment: Alignment.center,
      decoration: BoxDecoration(
        color: Color.alphaBlend(color.withValues(alpha: 0.16), t.surface),
        shape: BoxShape.circle,
      ),
      child: glyph ?? Icon(icon, size: side * 0.55, color: color),
    );
  }
}

/// A panel's header: a title at `bodySize`/semibold — a compact popover's
/// own scale, not a full page's `titleSize` — an unread-count pill beside
/// it, and right-aligned icon actions (decision 161's redesign). Any panel
/// with the same shape should reuse this rather than hand-rolling a title
/// row.
class InboxHeader extends StatelessWidget {
  const InboxHeader({
    super.key,
    required this.title,
    this.unreadCount = 0,
    this.actions = const [],
  });

  final String title;
  final int unreadCount;
  final List<Widget> actions;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Row(
      children: [
        // `Expanded` (not `Flexible` beside a `Spacer`): the two would
        // split the free space evenly by their equal flex, truncating a
        // short title that has plenty of room — this claims all of it, so
        // only a title actually too long for what's left ellipsizes.
        Expanded(
          child: Row(
            children: [
              Flexible(
                child: Text(
                  title,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: TextStyle(
                    fontFamily: StormTokens.sansFamily,
                    fontSize: t.bodySize,
                    fontWeight: FontWeight.w600,
                    color: t.text,
                    height: 1.2,
                  ),
                ),
              ),
              if (unreadCount > 0) ...[
                SizedBox(width: t.sp * 0.75),
                CountBadge(count: unreadCount, color: t.accent, small: true),
              ],
            ],
          ),
        ),
        for (final (i, a) in actions.indexed) ...[
          if (i > 0) SizedBox(width: t.sp * 0.25),
          a,
        ],
      ],
    );
  }
}

/// The "···" that replaces a [NotificationRow]'s time on hover, focus or
/// long-press.
class _RowMenuButton extends StatelessWidget {
  const _RowMenuButton({super.key, required this.onTap});

  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Semantics(
      button: true,
      label: 'More actions',
      excludeSemantics: true,
      onTap: onTap,
      child: InkWell(
        onTap: onTap,
        borderRadius: BorderRadius.circular(t.rControl * 0.6),
        child: Padding(
          padding: EdgeInsets.all(t.sp * 0.375),
          child: Icon(
            LucideIcons.ellipsis,
            size: t.labelSize * 1.2,
            color: t.text2,
          ),
        ),
      ),
    );
  }
}

/// One row in a notice list (decision 161's redesign): a leading
/// [KindBadge] or similar glyph, a title the caller builds as spans (so it
/// can bold part of it — a session's name), an optional meta line, an
/// optional status tag, and an optional quoted body (another voice's own
/// words). The trailing time swaps for a "···" menu on hover, keyboard
/// focus, or long-press; [focused] draws the keyboard's own ring.
class NotificationRow extends StatefulWidget {
  const NotificationRow({
    super.key,
    required this.leading,
    required this.title,
    this.subtitle,
    this.tag,
    this.body,
    this.unread = false,
    this.time,
    this.focused = false,
    this.semanticLabel,
    this.onTap,
    this.onLongPress,
    this.onMenu,
  });

  final Widget leading;

  /// Built by the caller so it can bold the part that names a session.
  final List<InlineSpan> title;
  final String? subtitle;

  /// A held reason, drawn beside [subtitle].
  final Widget? tag;

  /// An agent's or a terminal's own words, quoted underneath.
  final Widget? body;
  final bool unread;
  final String? time;

  /// The keyboard's own ring (↑/↓ in the inbox).
  final bool focused;
  final String? semanticLabel;
  final VoidCallback? onTap;
  final VoidCallback? onLongPress;

  /// Opens this row's menu, anchored to the key this receives.
  final void Function(GlobalKey anchor)? onMenu;

  @override
  State<NotificationRow> createState() => _NotificationRowState();
}

class _NotificationRowState extends State<NotificationRow> {
  final _anchor = GlobalKey();
  bool _hover = false;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final showMenu = widget.onMenu != null && (_hover || widget.focused);
    final content = Padding(
      padding: EdgeInsets.symmetric(
        horizontal: t.sp * 0.75,
        vertical: t.sp * 0.875,
      ),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          widget.leading,
          SizedBox(width: t.sp * 1.25),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              mainAxisSize: MainAxisSize.min,
              children: [
                Row(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Expanded(
                      child: Text.rich(
                        TextSpan(children: widget.title),
                        maxLines: 2,
                        overflow: TextOverflow.ellipsis,
                        style: TextStyle(
                          fontFamily: StormTokens.sansFamily,
                          fontSize: t.codeSize,
                          fontWeight: widget.unread
                              ? FontWeight.w500
                              : FontWeight.w400,
                          // `text3`, not `text2`: weight alone read too
                          // close between read and unread (coordinator
                          // review item 6).
                          color: widget.unread ? t.text : t.text3,
                          height: 1.35,
                        ),
                      ),
                    ),
                    if (widget.unread) ...[
                      SizedBox(width: t.sp * 0.5),
                      Padding(
                        padding: EdgeInsets.only(top: t.sp * 0.5),
                        child: Container(
                          width: t.sp * 0.625,
                          height: t.sp * 0.625,
                          decoration: BoxDecoration(
                            shape: BoxShape.circle,
                            color: t.accent,
                          ),
                        ),
                      ),
                    ],
                  ],
                ),
                if (widget.subtitle != null || widget.tag != null) ...[
                  SizedBox(height: t.sp * 0.3),
                  Row(
                    children: [
                      if (widget.subtitle != null)
                        Flexible(
                          child: Text(
                            widget.subtitle!,
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: TextStyle(
                              fontFamily: StormTokens.sansFamily,
                              fontSize: t.labelSize * 1.09,
                              color: t.text3,
                            ),
                          ),
                        ),
                      if (widget.subtitle != null && widget.tag != null)
                        SizedBox(width: t.sp * 0.75),
                      if (widget.tag != null) Flexible(child: widget.tag!),
                    ],
                  ),
                ],
                if (widget.body != null) ...[
                  SizedBox(height: t.sp * 0.5),
                  widget.body!,
                ],
              ],
            ),
          ),
          SizedBox(width: t.sp * 0.5),
          SizedBox(
            width: t.sp * 2.75,
            child: Align(
              alignment: Alignment.topRight,
              child: showMenu
                  ? _RowMenuButton(
                      key: _anchor,
                      onTap: () => widget.onMenu!(_anchor),
                    )
                  : widget.time == null
                  ? const SizedBox.shrink()
                  : Padding(
                      padding: EdgeInsets.only(top: t.sp * 0.25),
                      child: Text(
                        widget.time!,
                        style: TextStyle(
                          fontFamily: StormTokens.monoFamily,
                          fontSize: t.labelSize,
                          color: t.text3,
                        ),
                      ),
                    ),
            ),
          ),
        ],
      ),
    );

    final row = Semantics(
      label: widget.semanticLabel,
      button: true,
      excludeSemantics: widget.semanticLabel != null,
      onTap: widget.onTap,
      child: Container(
        decoration: widget.focused
            ? BoxDecoration(
                border: Border.all(color: t.accent, width: t.bw * 1.5),
                borderRadius: BorderRadius.circular(t.rControl),
              )
            : null,
        child: InkWell(
          onTap: widget.onTap,
          onLongPress:
              widget.onLongPress ??
              (widget.onMenu == null ? null : () => widget.onMenu!(_anchor)),
          borderRadius: BorderRadius.circular(t.rControl),
          child: content,
        ),
      ),
    );
    return MouseRegion(
      onEnter: (_) => setState(() => _hover = true),
      onExit: (_) => setState(() => _hover = false),
      child: row,
    );
  }
}

/// A folded run of a session's consecutive notices (decision 161's
/// redesign, item 5): "N updates", the newest one's own line under it, and
/// a chevron that expands the individual rows.
class NotificationGroupRow extends StatelessWidget {
  const NotificationGroupRow({
    super.key,
    required this.leading,
    required this.title,
    this.subtitle,
    this.unread = false,
    required this.expanded,
    required this.onToggle,
    this.focused = false,
    this.semanticLabel,
  });

  final Widget leading;

  /// Built by the caller so it can bold the session's name.
  final List<InlineSpan> title;
  final String? subtitle;
  final bool unread;
  final bool expanded;
  final VoidCallback onToggle;
  final bool focused;
  final String? semanticLabel;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Semantics(
      label: semanticLabel,
      button: true,
      excludeSemantics: semanticLabel != null,
      onTap: onToggle,
      child: Container(
        decoration: focused
            ? BoxDecoration(
                border: Border.all(color: t.accent, width: t.bw * 1.5),
                borderRadius: BorderRadius.circular(t.rControl),
              )
            : null,
        child: InkWell(
          onTap: onToggle,
          borderRadius: BorderRadius.circular(t.rControl),
          child: Padding(
            padding: EdgeInsets.symmetric(
              horizontal: t.sp * 0.75,
              vertical: t.sp * 0.875,
            ),
            child: Row(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                leading,
                SizedBox(width: t.sp * 1.25),
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      Row(
                        children: [
                          Expanded(
                            child: Text.rich(
                              TextSpan(children: title),
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                              style: TextStyle(
                                fontFamily: StormTokens.sansFamily,
                                fontSize: t.codeSize,
                                fontWeight: unread
                                    ? FontWeight.w500
                                    : FontWeight.w400,
                                color: unread ? t.text : t.text3,
                              ),
                            ),
                          ),
                          if (unread) ...[
                            SizedBox(width: t.sp * 0.5),
                            Container(
                              width: t.sp * 0.625,
                              height: t.sp * 0.625,
                              decoration: BoxDecoration(
                                shape: BoxShape.circle,
                                color: t.accent,
                              ),
                            ),
                          ],
                        ],
                      ),
                      if (subtitle != null) ...[
                        SizedBox(height: t.sp * 0.3),
                        Text(
                          subtitle!,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: TextStyle(
                            fontFamily: StormTokens.sansFamily,
                            fontSize: t.labelSize * 1.09,
                            color: t.text3,
                          ),
                        ),
                      ],
                    ],
                  ),
                ),
                SizedBox(width: t.sp * 0.5),
                Icon(
                  expanded
                      ? LucideIcons.chevron_down
                      : LucideIcons.chevron_right,
                  size: t.labelSize * 1.2,
                  color: t.text3,
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }
}

/// A controller that draws every character but a newline as a bullet, so a
/// multiline secret (a pasted private key) can be hidden: Flutter refuses
/// `obscureText` on more than one line. The text itself is unchanged.
class MaskedTextController extends TextEditingController {
  MaskedTextController({super.text});

  static final _visible = RegExp(r'[^\n]');

  @override
  TextSpan buildTextSpan({
    required BuildContext context,
    TextStyle? style,
    required bool withComposing,
  }) => TextSpan(style: style, text: text.replaceAll(_visible, '\u2022'));
}

/// A themed text field. Never sets a border: passing one discards the fill,
/// stroke and `rControl` radius that `inputDecorationTheme` supplies.
class StormInput extends StatelessWidget {
  const StormInput({
    super.key,
    this.controller,
    this.focusNode,
    this.hintText,
    this.labelText,
    this.prefixIcon,
    this.suffix,
    this.autofocus = false,
    this.obscureText = false,
    this.autocorrect = true,
    this.enableSuggestions = true,
    this.enableIMEPersonalizedLearning = true,
    this.contextMenuBuilder,
    this.allowCopy = true,
    this.enabled = true,
    this.keyboardType,
    this.textCapitalization = TextCapitalization.none,
    this.textInputAction,
    this.inputFormatters,
    this.onChanged,
    this.onSubmitted,
    this.minLines,
    this.maxLines = 1,
  });

  final TextEditingController? controller;
  final FocusNode? focusNode;
  final String? hintText;
  final String? labelText;
  final IconData? prefixIcon;
  final Widget? suffix;
  final bool autofocus;
  final bool obscureText;
  final bool autocorrect;

  /// Off, with [enableIMEPersonalizedLearning], for a field that holds a
  /// secret, so the keyboard does not learn it.
  final bool enableSuggestions;
  final bool enableIMEPersonalizedLearning;

  /// Replaces the selection menu, e.g. [withoutCopyOrCut].
  final EditableTextContextMenuBuilder? contextMenuBuilder;

  /// False for a field that holds a secret: no Copy or Cut in the menu, and
  /// the copy and cut shortcuts do nothing. Paste still works.
  final bool allowCopy;
  final bool enabled;
  final TextInputType? keyboardType;
  final TextCapitalization textCapitalization;
  final TextInputAction? textInputAction;
  final List<TextInputFormatter>? inputFormatters;
  final ValueChanged<String>? onChanged;
  final ValueChanged<String>? onSubmitted;

  /// The default selection menu without Copy and Cut, for a field that holds
  /// a secret.
  static Widget withoutCopyOrCut(
    BuildContext context,
    EditableTextState state,
  ) => AdaptiveTextSelectionToolbar.buttonItems(
    anchors: state.contextMenuAnchors,
    buttonItems: [
      for (final item in state.contextMenuButtonItems)
        if (item.type != ContextMenuButtonType.copy &&
            item.type != ContextMenuButtonType.cut)
          item,
    ],
  );

  static Widget _defaultMenu(BuildContext context, EditableTextState state) =>
      AdaptiveTextSelectionToolbar.editableText(editableTextState: state);

  /// A multiline field ("What happened?") sets both this and [maxLines];
  /// the default keeps every existing single-line caller unchanged.
  final int? minLines;
  final int? maxLines;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final field = TextField(
      controller: controller,
      focusNode: focusNode,
      autofocus: autofocus,
      obscureText: obscureText,
      autocorrect: autocorrect,
      enableSuggestions: enableSuggestions,
      enableIMEPersonalizedLearning: enableIMEPersonalizedLearning,
      contextMenuBuilder:
          contextMenuBuilder ?? (allowCopy ? _defaultMenu : withoutCopyOrCut),
      enabled: enabled,
      keyboardType: keyboardType,
      textCapitalization: textCapitalization,
      textInputAction: textInputAction,
      inputFormatters: inputFormatters,
      onChanged: onChanged,
      onSubmitted: onSubmitted,
      minLines: minLines,
      maxLines: maxLines,
      style: TextStyle(
        fontFamily: StormTokens.sansFamily,
        fontSize: t.bodySize,
        color: t.text,
      ),
      decoration: InputDecoration(
        isDense: true,
        hintText: hintText,
        labelText: labelText,
        prefixIcon: prefixIcon == null
            ? null
            : Icon(prefixIcon, size: t.bodySize, color: t.text3),
        prefixIconConstraints: prefixIcon == null
            ? null
            : BoxConstraints(minWidth: t.sp * 4.5, minHeight: t.sp * 2),
        suffixIcon: suffix,
      ),
    );
    if (allowCopy) return field;
    return Shortcuts(
      shortcuts: const {
        SingleActivator(LogicalKeyboardKey.keyC, control: true):
            DoNothingIntent(),
        SingleActivator(LogicalKeyboardKey.keyC, meta: true): DoNothingIntent(),
        SingleActivator(LogicalKeyboardKey.keyX, control: true):
            DoNothingIntent(),
        SingleActivator(LogicalKeyboardKey.keyX, meta: true): DoNothingIntent(),
        SingleActivator(LogicalKeyboardKey.insert, control: true):
            DoNothingIntent(),
        SingleActivator(LogicalKeyboardKey.delete, shift: true):
            DoNothingIntent(),
      },
      child: field,
    );
  }
}

/// A rounded square at `rControl * 0.5`. Material's own is 18px of box inside
/// 48px of tap target, which cannot sit in a property row.
class StormCheckbox extends StatelessWidget {
  const StormCheckbox({
    super.key,
    required this.value,
    required this.onChanged,
    this.size,
  });

  final bool value;
  final ValueChanged<bool>? onChanged;
  final double? size;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final side = size ?? t.sp * 2.25;

    return GestureDetector(
      onTap: onChanged == null ? null : () => onChanged!(!value),
      behavior: HitTestBehavior.opaque,
      child: Container(
        width: side,
        height: side,
        alignment: Alignment.center,
        decoration: BoxDecoration(
          color: value ? t.accent : null,
          borderRadius: BorderRadius.circular(t.rControl * 0.5),
          border: value ? null : Border.all(color: t.text3, width: t.bw * 1.5),
        ),
        child: value
            // System text scale must not inflate the mark past the box —
            // the box itself is already sized for the user's Storm font size.
            ? Icon(
                LucideIcons.check,
                size: side * 0.72,
                color: t.onAccent,
                applyTextScaling: false,
              )
            : null,
      ),
    );
  }
}

/// A [StormCheckbox] with its label (or anything else) beside it, wrapped so
/// tapping anywhere in the row — not just the small box — toggles it: the
/// shape that kept appearing hand-rolled (a report's "Include diagnostics",
/// `crew_add.dart`'s session picker).
class StormCheckboxRow extends StatelessWidget {
  const StormCheckboxRow({
    super.key,
    required this.value,
    required this.onChanged,
    required this.child,
    this.checkboxKey,
    this.checkboxSize,
    this.padding,
    this.borderRadius,
  });

  final bool value;
  final ValueChanged<bool>? onChanged;

  /// Everything after the checkbox — usually a `Text`, sometimes more (a
  /// trailing detail, as in `crew_add.dart`'s session rows).
  final Widget child;

  /// So a caller can still find the checkbox itself by key.
  final Key? checkboxKey;
  final double? checkboxSize;
  final EdgeInsetsGeometry? padding;
  final BorderRadius? borderRadius;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final live = onChanged != null;
    return Semantics(
      checked: value,
      enabled: live,
      child: Opacity(
        opacity: live ? 1 : 0.5,
        child: InkWell(
          onTap: live ? () => onChanged!(!value) : null,
          borderRadius: borderRadius ?? BorderRadius.circular(t.rControl * 0.6),
          child: Padding(
            padding: padding ?? EdgeInsets.symmetric(vertical: t.sp * 0.5),
            child: Row(
              children: [
                StormCheckbox(
                  key: checkboxKey,
                  value: value,
                  size: checkboxSize,
                  onChanged: onChanged,
                ),
                SizedBox(width: t.sp),
                Expanded(child: child),
              ],
            ),
          ),
        ),
      ),
    );
  }
}

/// A square image preview with a remove button in its corner — a screenshot
/// attached to a report (decision 162a), or any other image chosen before
/// it's confirmed.
class ImageThumbnail extends StatelessWidget {
  const ImageThumbnail({
    super.key,
    required this.image,
    required this.onRemove,
    this.size,
  });

  final ImageProvider image;
  final VoidCallback onRemove;
  final double? size;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final side = size ?? t.sp * 11;
    return SizedBox(
      width: side,
      height: side,
      child: Stack(
        children: [
          ClipRRect(
            borderRadius: BorderRadius.circular(t.rControl),
            child: Image(
              image: image,
              width: side,
              height: side,
              fit: BoxFit.cover,
            ),
          ),
          Positioned(
            top: t.sp * 0.5,
            right: t.sp * 0.5,
            child: Material(
              color: t.surface.withValues(alpha: 0.85),
              shape: const CircleBorder(),
              child: InkWell(
                onTap: onRemove,
                customBorder: const CircleBorder(),
                child: Padding(
                  padding: EdgeInsets.all(t.sp * 0.375),
                  child: Icon(
                    LucideIcons.x,
                    size: t.labelSize,
                    color: t.text,
                    semanticLabel: 'Remove',
                  ),
                ),
              ),
            ),
          ),
        ],
      ),
    );
  }
}

/// A block of monospace text: `surface2`, bordered, scrollable, selectable,
/// with an optional "Copy" action — the shape that kept appearing hand-rolled
/// for anything code- or log-shaped (a JSON preview, a diagnostics dump).
class CodeBlock extends StatelessWidget {
  const CodeBlock({
    super.key,
    required this.text,
    this.maxHeight,
    this.showCopy = false,
    this.onCopied,
    this.copyButtonKey,
  });

  final String text;
  final double? maxHeight;

  /// Shows a "Copy" action above the block, wired to [onCopied].
  final bool showCopy;

  /// Called after a copy attempt — `clipboard_copy.dart`'s own semantics:
  /// `false` only for a genuine platform failure. The caller decides how to
  /// say so, usually a snackbar.
  final ValueChanged<bool>? onCopied;
  final Key? copyButtonKey;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final panel = Container(
      padding: EdgeInsets.all(t.sp * 1.5),
      decoration: BoxDecoration(
        color: t.surface2,
        borderRadius: BorderRadius.circular(t.rControl),
        border: Border.all(color: t.border, width: t.bw),
      ),
      child: SingleChildScrollView(
        child: SelectableText(
          text,
          style: TextStyle(
            fontFamily: StormTokens.monoFamily,
            fontSize: t.labelSize * 1.09,
            color: t.text,
          ),
        ),
      ),
    );
    final bounded = maxHeight == null
        ? panel
        : ConstrainedBox(
            constraints: BoxConstraints(maxHeight: maxHeight!),
            child: panel,
          );
    if (!showCopy) return bounded;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      mainAxisSize: MainAxisSize.min,
      children: [
        Align(
          alignment: Alignment.centerRight,
          child: StormButton.text(
            key: copyButtonKey,
            label: 'Copy',
            onPressed: () =>
                copyToClipboard(text).then((ok) => onCopied?.call(ok)),
          ),
        ),
        SizedBox(height: t.sp),
        bounded,
      ],
    );
  }
}

/// One line in a popover or sheet, at token padding rather than `ListTile`'s
/// 56px Material rhythm.
class PopoverItem extends StatelessWidget {
  const PopoverItem({
    super.key,
    required this.label,
    this.leading,
    this.trailing,
    this.subtitle,
    this.onTap,
    this.tone = PopoverTone.normal,
    this.selected = false,
    this.tooltip,
  });

  final String label;

  /// The whole label on hover, for a label its menu elides.
  final String? tooltip;
  final Widget? leading;
  final Widget? trailing;
  final String? subtitle;
  final VoidCallback? onTap;
  final PopoverTone tone;
  final bool selected;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final color = switch (tone) {
      PopoverTone.normal => t.text,
      PopoverTone.accent => t.accent,
      PopoverTone.muted => t.text3,
      PopoverTone.danger => t.danger,
    };

    final item = InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(t.rControl * 0.8),
      child: Container(
        width: double.infinity,
        padding: EdgeInsets.symmetric(horizontal: t.sp * 0.75, vertical: t.sp),
        decoration: BoxDecoration(
          color: selected ? t.accentSoft : null,
          borderRadius: BorderRadius.circular(t.rControl * 0.8),
        ),
        child: Row(
          children: [
            if (leading != null) ...[leading!, SizedBox(width: t.sp)],
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                mainAxisSize: MainAxisSize.min,
                children: [
                  Text(
                    label,
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: popoverItemStyle(t).copyWith(color: color),
                  ),
                  if (subtitle != null)
                    Text(
                      subtitle!,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                        fontFamily: StormTokens.sansFamily,
                        fontSize: t.labelSize,
                        color: t.text3,
                      ),
                    ),
                ],
              ),
            ),
            if (trailing != null) ...[SizedBox(width: t.sp), trailing!],
          ],
        ),
      ),
    );
    return tooltip == null ? item : Tooltip(message: tooltip, child: item);
  }
}

enum PopoverTone { normal, accent, muted, danger }

/// A [PopoverItem]'s label face, also what menus measure to fit their lines.
TextStyle popoverItemStyle(StormTokens t) =>
    TextStyle(fontFamily: StormTokens.sansFamily, fontSize: t.codeSize);

/// A number and what it counts, as the dashboard shows them.
class StatBlock extends StatelessWidget {
  const StatBlock({super.key, required this.value, required this.label});

  final String value;
  final String label;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      mainAxisSize: MainAxisSize.min,
      children: [
        Text(
          value,
          style: TextStyle(
            fontFamily: StormTokens.sansFamily,
            fontSize: t.headingSize * 1.3,
            fontWeight: FontWeight.w600,
            color: t.text,
            height: 1.1,
          ),
        ),
        Text(
          label,
          style: TextStyle(
            fontFamily: StormTokens.sansFamily,
            fontSize: t.codeSize,
            color: t.text3,
          ),
        ),
      ],
    );
  }
}

// ---- rows, bars and cards -------------------------------------------

/// A note in a list: title and one metadata line.
class NoteRow extends StatelessWidget {
  const NoteRow({
    super.key,
    required this.title,
    this.meta,
    this.leading,
    this.trailing,
    this.onTap,
    this.onLongPress,
    this.divider = false,
    this.selected = false,
    this.padding,
    this.dense = false,
  });

  final String title;
  final String? meta;
  final Widget? leading;
  final Widget? trailing;
  final VoidCallback? onTap;
  final VoidCallback? onLongPress;
  final bool divider;
  final bool selected;
  final EdgeInsetsGeometry? padding;

  /// The sidebar's step down: the design's tree is set at 13px where a
  /// full-width list row is 15.
  final bool dense;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return InkWell(
      onTap: onTap,
      onLongPress: onLongPress,
      // Rounded only in the sidebar's tree, where a row is a standalone thing
      // you select. In a divided list it is a row, and a radius there draws a
      // card around every entry — and worse, Flutter renders a bottom-only
      // border on a rounded decoration as the bottom *arc* of that rect, so
      // the rule under the last row curled up at both ends.
      borderRadius: dense
          ? BorderRadius.circular(t.rControl)
          : BorderRadius.zero,
      child: Container(
        padding:
            padding ??
            EdgeInsets.symmetric(horizontal: t.sp * 1.75, vertical: t.sp * 2),
        decoration: BoxDecoration(
          color: selected ? t.accentSoft : null,
          borderRadius: dense ? BorderRadius.circular(t.rControl) : null,
          border: divider
              ? Border(
                  bottom: BorderSide(color: t.border, width: t.bw),
                )
              : null,
        ),
        child: Row(
          children: [
            if (leading != null) ...[leading!, SizedBox(width: t.sp * 1.5)],
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                mainAxisSize: MainAxisSize.min,
                children: [
                  Text(
                    title,
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: TextStyle(
                      fontFamily: StormTokens.sansFamily,
                      fontSize: dense ? t.codeSize : t.bodySize * 0.95,
                      fontWeight: dense ? FontWeight.w400 : FontWeight.w600,
                      color: dense ? t.text2 : t.text,
                      height: 1.3,
                    ),
                  ),
                  if (meta != null) ...[
                    SizedBox(height: t.sp * 0.375),
                    Text(
                      meta!,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                        fontFamily: StormTokens.sansFamily,
                        fontSize: t.codeSize,
                        color: t.text3,
                        height: 1.2,
                      ),
                    ),
                  ],
                ],
              ),
            ),
            if (trailing != null) ...[SizedBox(width: t.sp), trailing!],
          ],
        ),
      ),
    );
  }
}

/// A folder in a list: glyph, name, count, chevron.
class FolderRow extends StatelessWidget {
  const FolderRow({
    super.key,
    required this.name,
    this.count,
    this.onTap,
    this.onLongPress,
    this.divider = false,
    this.leading,
    this.chevron = true,
    this.padding,
    this.dense = false,
  });

  final String name;
  final int? count;
  final VoidCallback? onTap;
  final VoidCallback? onLongPress;
  final bool divider;

  /// Replaces the folder glyph — the sidebar tree passes its twisty.
  final Widget? leading;
  final bool chevron;
  final EdgeInsetsGeometry? padding;

  /// See [NoteRow.dense].
  final bool dense;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return InkWell(
      onTap: onTap,
      onLongPress: onLongPress,
      borderRadius: dense
          ? BorderRadius.circular(t.rControl)
          : BorderRadius.zero,
      child: Container(
        padding:
            padding ??
            EdgeInsets.symmetric(horizontal: t.sp * 1.75, vertical: t.sp * 2),
        decoration: divider
            ? BoxDecoration(
                border: Border(
                  bottom: BorderSide(color: t.border, width: t.bw),
                ),
              )
            : null,
        child: Row(
          children: [
            // Grey, not accent: the folder glyph is furniture, and accent is
            // reserved for what is interactive.
            // The same solid folder the nav pill carries. Lucide's outline
            // folder is a different weight from the glyph two inches below it
            // on the same screen.
            leading ??
                StormIcon(StormGlyph.folder, size: t.bodySize, color: t.text2),
            SizedBox(width: dense ? t.sp : t.sp * 1.5),
            Expanded(
              child: Text(
                name,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: TextStyle(
                  fontFamily: StormTokens.sansFamily,
                  fontSize: dense ? t.codeSize : t.bodySize * 0.95,
                  fontWeight: FontWeight.w500,
                  color: dense ? t.text2 : t.text,
                ),
              ),
            ),
            if (count != null)
              Text(
                '$count',
                style: TextStyle(
                  fontFamily: StormTokens.sansFamily,
                  fontSize: dense ? t.labelSize : t.codeSize,
                  color: t.text3,
                ),
              ),
            if (chevron) ...[
              SizedBox(width: t.sp * 0.75),
              Icon(LucideIcons.chevron_right, size: t.bodySize, color: t.text2),
            ],
          ],
        ),
      ),
    );
  }
}

/// One step in a [Breadcrumb].
@immutable
class Crumb {
  const Crumb(this.label, {this.onTap});

  final String label;
  final VoidCallback? onTap;
}

/// `Vaults › Work › Projects` — mono, accent where it navigates.
class Breadcrumb extends StatelessWidget {
  const Breadcrumb({super.key, required this.crumbs});

  final List<Crumb> crumbs;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    // Code-sized, not label-sized: the breadcrumb is read, not glanced at,
    // and at the label step it disappeared under the bubbles above it.
    final mono = TextStyle(
      fontFamily: StormTokens.monoFamily,
      fontSize: t.bodySize * 0.95,
      color: t.text2,
      height: 1.2,
    );

    final children = <Widget>[];
    for (var i = 0; i < crumbs.length; i++) {
      if (i > 0) {
        children.add(
          Padding(
            padding: EdgeInsets.symmetric(horizontal: t.sp * 0.5),
            child: Text('›', style: mono),
          ),
        );
      }
      final crumb = crumbs[i];
      final last = i == crumbs.length - 1;
      final label = Text(
        crumb.label,
        maxLines: 1,
        overflow: TextOverflow.ellipsis,
        style: mono.copyWith(
          color: last ? t.text : (crumb.onTap != null ? t.accent : t.text3),
        ),
      );
      children.add(
        crumb.onTap == null
            ? label
            : GestureDetector(onTap: crumb.onTap, child: label),
      );
    }

    // Left-aligned, not reversed. `reverse: true` parks a short trail against
    // the right edge, where on a phone it sits underneath the settings bubble.
    return SingleChildScrollView(
      scrollDirection: Axis.horizontal,
      child: Row(mainAxisSize: MainAxisSize.min, children: children),
    );
  }
}

/// A first-segment heading over its child tags.
class TagGroup extends StatelessWidget {
  const TagGroup({
    super.key,
    required this.name,
    required this.tags,
    this.onTagTap,
  });

  final String name;
  final List<String> tags;
  final void Function(String tag)? onTagTap;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      mainAxisSize: MainAxisSize.min,
      children: [
        Text(
          name,
          style: TextStyle(
            fontFamily: StormTokens.sansFamily,
            fontSize: t.codeSize,
            fontWeight: FontWeight.w600,
            color: t.text2,
          ),
        ),
        SizedBox(height: t.sp * 0.75),
        Wrap(
          spacing: t.sp * 0.75,
          runSpacing: t.sp * 0.75,
          children: [
            for (final tag in tags)
              TagChip(
                label: tag,
                onTap: onTagTap == null ? null : () => onTagTap!(tag),
              ),
          ],
        ),
      ],
    );
  }
}

/// `v12 · Saved`, with the save error if there is one.
class StatusBar extends StatelessWidget {
  const StatusBar({
    super.key,
    required this.version,
    required this.label,
    required this.tone,
    this.error,
  });

  final int version;
  final String label;
  final SaveTone tone;
  final String? error;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final mono = TextStyle(
      fontFamily: StormTokens.monoFamily,
      fontSize: t.labelSize,
      color: t.text3,
    );

    return Row(
      children: [
        Text('v$version', style: mono),
        Text('  ·  ', style: mono),
        SaveStateLabel(label: label, tone: tone),
        const Spacer(),
        if (error != null) ...[
          Icon(
            LucideIcons.circle_alert,
            size: t.labelSize * 1.2,
            color: t.danger,
          ),
          SizedBox(width: t.sp * 0.5),
          Flexible(
            child: Text(
              error!,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: mono.copyWith(color: t.danger),
            ),
          ),
        ],
      ],
    );
  }
}

/// A vault on the dashboard: initial on an accent tile, name, count, status.
class VaultCard extends StatelessWidget {
  const VaultCard({
    super.key,
    required this.name,
    required this.tile,
    required this.subtitle,
    this.status,
    this.muted = false,
    this.tinted = true,
    this.onTap,
    this.onLongPress,
  });

  final String name;

  /// The accent ground behind the initial, already resolved for this theme.
  final Color tile;

  /// False when [tile] is the neutral surface rather than an accent, which is
  /// what an uncoloured vault gets. [kTileInk] on it is black on near-black.
  final bool tinted;
  final String subtitle;
  final DotStatus? status;
  final bool muted;
  final VoidCallback? onTap;
  final VoidCallback? onLongPress;

  static String initialOf(String name) {
    final trimmed = name.trim();
    return trimmed.isEmpty ? 'S' : trimmed.characters.first.toUpperCase();
  }

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final side = t.sp * 5;

    return InkWell(
      borderRadius: BorderRadius.circular(t.rCard),
      onTap: onTap,
      onLongPress: onLongPress,
      child: Container(
        padding: EdgeInsets.all(t.cardPad * 0.6),
        decoration: BoxDecoration(
          color: t.surface,
          borderRadius: BorderRadius.circular(t.rCard),
          border: Border.all(
            color: muted ? t.danger.withValues(alpha: 0.5) : t.border,
            width: t.bw,
          ),
        ),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          mainAxisSize: MainAxisSize.min,
          children: [
            Container(
              width: side,
              height: side,
              alignment: Alignment.center,
              decoration: BoxDecoration(
                color: muted ? t.danger.withValues(alpha: 0.15) : tile,
                borderRadius: BorderRadius.circular(t.rControl),
              ),
              child: Text(
                initialOf(name),
                style: TextStyle(
                  fontFamily: StormTokens.sansFamily,
                  fontSize: t.codeSize,
                  fontWeight: FontWeight.w600,
                  color: muted
                      ? t.danger
                      : tinted
                      ? kTileInk
                      : t.text2,
                ),
              ),
            ),
            SizedBox(height: t.sp * 1.25),
            Text(
              name,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                fontFamily: StormTokens.sansFamily,
                fontSize: t.codeSize,
                fontWeight: FontWeight.w600,
                color: t.text,
              ),
            ),
            SizedBox(height: t.sp * 0.5),
            Row(
              children: [
                if (status != null) ...[
                  StatusDot(status: status!, size: t.sp * 0.75),
                  SizedBox(width: t.sp * 0.75),
                ],
                Flexible(
                  child: Text(
                    subtitle,
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: TextStyle(
                      fontFamily: StormTokens.sansFamily,
                      fontSize: t.labelSize,
                      color: t.text3,
                    ),
                  ),
                ),
              ],
            ),
          ],
        ),
      ),
    );
  }
}

/// A paragraph's measure on a page that fills the pane: about 72 characters
/// of UI type. Only the text is held to it; the page's cards, tables and
/// grids take the width.
class ReadingMeasure extends StatelessWidget {
  const ReadingMeasure({super.key, required this.child});

  final Widget child;

  @override
  Widget build(BuildContext context) => Align(
    alignment: AlignmentDirectional.centerStart,
    child: ConstrainedBox(
      constraints: BoxConstraints(maxWidth: context.tokens.sp * 72),
      child: child,
    ),
  );
}
