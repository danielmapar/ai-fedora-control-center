#!/usr/bin/env python3
"""WCAG 2.1 AA (>= 4.5:1) contrast gate for AI Fedora Control Center stylesheets.

Implements a genuine CSS selector matcher supporting comma-separated selector lists,
compound classes (.a.b), descendant (A B) and child (A > B) combinators, pseudo-classes
(:hover, :active, :checked, :focus, :insensitive, :disabled), W3C specificity, source
order, !important, ancestor `color:` inheritance, and RGBA alpha compositing over
GNOME Shell's measured dark-glass surfaces:
  menu_bg = rgb(54, 54, 58)
  card_bg = rgb(63, 63, 66)

Supports `--self-test` to verify negative controls (single-class, compound `.a.b`,
descendant+compound `.ac-root .a.b`, `:focus`, inherited parent color, and low-alpha
foreground overrides all reliably fail).
"""
import argparse
from dataclasses import dataclass
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
EXT_DIR = ROOT / "extension" / "ai-control@danielmapar"
CSS_FILES = [
    EXT_DIR / "styles-core.css",
    EXT_DIR / "styles-hardware.css",
]

MENU_BG = (54.0, 54.0, 58.0)
CARD_BG = (63.0, 63.0, 66.0)


@dataclass(frozen=True)
class Node:
    classes: frozenset[str]
    pseudos: frozenset[str] = frozenset()
    tag: str = "widget"
    ids: frozenset[str] = frozenset()


@dataclass(frozen=True)
class SimpleSelector:
    tag: str | None
    ids: frozenset[str]
    classes: frozenset[str]
    pseudos: frozenset[str]
    specificity: tuple[int, int, int]


@dataclass(frozen=True)
class CssRule:
    segments: tuple[SimpleSelector, ...]
    combinators: tuple[str, ...]
    specificity: tuple[int, int, int]
    order: int
    declarations: dict[str, tuple[str, bool]]  # prop -> (value, important)


def node(*classes: str, pseudos: tuple[str, ...] | set[str] = (), tag: str = "widget") -> Node:
    return Node(classes=frozenset(classes), pseudos=frozenset(pseudos), tag=tag)


def srgb_to_lin(c: float) -> float:
    c = max(0.0, min(255.0, c)) / 255.0
    return c / 12.92 if c <= 0.04045 else ((c + 0.055) / 1.055) ** 2.4


def luminance(rgb: tuple[float, float, float]) -> float:
    return 0.2126 * srgb_to_lin(rgb[0]) + 0.7152 * srgb_to_lin(rgb[1]) + 0.0722 * srgb_to_lin(rgb[2])


def contrast(fg: tuple[float, float, float], bg: tuple[float, float, float]) -> float:
    l1, l2 = sorted([luminance(fg), luminance(bg)], reverse=True)
    return (l1 + 0.05) / (l2 + 0.05)


def blend(fg_rgb: tuple[float, float, float], alpha: float, bg_rgb: tuple[float, float, float]) -> tuple[float, float, float]:
    return tuple(fg_rgb[i] * alpha + bg_rgb[i] * (1.0 - alpha) for i in range(3))


def parse_color(val: str) -> tuple[tuple[float, float, float], float]:
    val = val.strip()
    if val.startswith("#"):
        h = val[1:]
        if len(h) == 3:
            h = "".join(ch * 2 for ch in h)
        if len(h) == 6:
            return (float(int(h[0:2], 16)), float(int(h[2:4], 16)), float(int(h[4:6], 16))), 1.0
    m = re.match(r"rgba?\(\s*([0-9.]+)\s*,\s*([0-9.]+)\s*,\s*([0-9.]+)(?:\s*,\s*([0-9.]+))?\s*\)", val)
    if m:
        r, g, b = float(m.group(1)), float(m.group(2)), float(m.group(3))
        a = float(m.group(4)) if m.group(4) is not None else 1.0
        return (r, g, b), a
    if val.lower() == "transparent":
        return (0.0, 0.0, 0.0), 0.0
    raise ValueError(f"Unsupported color token: {val!r}")


_TOKEN_RE = re.compile(r"(#[A-Za-z0-9_-]+|\.[A-Za-z0-9_-]+|:[A-Za-z0-9_-]+|[A-Za-z*][A-Za-z0-9_-]*)")


def parse_simple_selector(token: str) -> SimpleSelector:
    tag: str | None = None
    ids: list[str] = []
    classes: list[str] = []
    pseudos: list[str] = []
    pos = 0
    for m in _TOKEN_RE.finditer(token):
        if m.start() != pos:
            raise ValueError(f"Unsupported selector syntax in {token!r}")
        part = m.group(1)
        pos = m.end()
        if part.startswith("#"):
            ids.append(part[1:])
        elif part.startswith("."):
            classes.append(part[1:])
        elif part.startswith(":"):
            pseudos.append(part[1:])
        else:
            tag = part
    if pos != len(token):
        raise ValueError(f"Unparsed selector remainder in {token!r}")
    spec = (len(ids), len(classes) + len(pseudos), 1 if (tag and tag != "*") else 0)
    return SimpleSelector(tag=tag, ids=frozenset(ids), classes=frozenset(classes), pseudos=frozenset(pseudos), specificity=spec)


def parse_selector(sel: str) -> tuple[tuple[SimpleSelector, ...], tuple[str, ...], tuple[int, int, int]]:
    norm = re.sub(r"\s*>\s*", " > ", sel.strip())
    raw_tokens = norm.split()
    segments: list[SimpleSelector] = []
    combinators: list[str] = []
    expect_seg = True
    for tok in raw_tokens:
        if tok == ">":
            if expect_seg or not segments:
                raise ValueError(f"Malformed child combinator in {sel!r}")
            combinators.append(">")
            expect_seg = True
        else:
            if not expect_seg:
                combinators.append(" ")
            segments.append(parse_simple_selector(tok))
            expect_seg = False
    if expect_seg or not segments:
        raise ValueError(f"Empty/incomplete selector {sel!r}")
    spec = (
        sum(s.specificity[0] for s in segments),
        sum(s.specificity[1] for s in segments),
        sum(s.specificity[2] for s in segments),
    )
    return tuple(segments), tuple(combinators), spec


def parse_css_rules(text: str) -> list[CssRule]:
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    rules: list[CssRule] = []
    order = 0
    for m in re.finditer(r"([^{}]+)\{([^{}]*)\}", text):
        decls: dict[str, tuple[str, bool]] = {}
        for decl in m.group(2).split(";"):
            if ":" not in decl:
                continue
            k, v = decl.split(":", 1)
            key = k.strip().lower()
            val = v.strip()
            imp = False
            if val.lower().endswith("!important"):
                imp = True
                val = val[:-10].strip()
            if key and val:
                prev = decls.get(key)
                # R11-08: Within a single rule block, a later non-!important declaration must NOT overwrite !important.
                if prev is None or imp or not prev[1]:
                    decls[key] = (val, imp)
        if not decls:
            continue
        for raw_sel in m.group(1).split(","):
            sel = raw_sel.strip()
            if not sel:
                continue
            segs, combs, spec = parse_selector(sel)
            order += 1
            rules.append(CssRule(segments=segs, combinators=combs, specificity=spec, order=order, declarations=decls))
    return rules


def matches_simple(seg: SimpleSelector, nd: Node) -> bool:
    if seg.tag is not None and seg.tag != "*" and seg.tag != nd.tag:
        return False
    return seg.ids.issubset(nd.ids) and seg.classes.issubset(nd.classes) and seg.pseudos.issubset(nd.pseudos)


def matches_chain(rule: CssRule, chain: list[Node]) -> bool:
    if not chain or not matches_simple(rule.segments[-1], chain[-1]):
        return False

    def match_left(seg_idx: int, node_idx: int) -> bool:
        if seg_idx < 0:
            return True
        comb = rule.combinators[seg_idx]
        target = rule.segments[seg_idx]
        if comb == ">":
            return node_idx > 0 and matches_simple(target, chain[node_idx - 1]) and match_left(seg_idx - 1, node_idx - 1)
        for k in range(node_idx - 1, -1, -1):
            if matches_simple(target, chain[k]) and match_left(seg_idx - 1, k):
                return True
        return False

    return match_left(len(rule.segments) - 2, len(chain) - 1)


def resolve_direct_prop(rules: list[CssRule], chain: list[Node], prop_name: str) -> str | None:
    best_rank: tuple[int, tuple[int, int, int], int] | None = None
    best_val: str | None = None
    for rule in rules:
        if prop_name not in rule.declarations:
            continue
        if not matches_chain(rule, chain):
            continue
        val, imp = rule.declarations[prop_name]
        rank = (1 if imp else 0, rule.specificity, rule.order)
        if best_rank is None or rank > best_rank:
            best_rank = rank
            best_val = val
    return best_val


def resolve_color(rules: list[CssRule], chain: list[Node]) -> tuple[tuple[float, float, float], float]:
    """Resolve actual CSS `color:` with real selector matching and ancestor inheritance."""
    for depth in range(len(chain), 0, -1):
        raw = resolve_direct_prop(rules, chain[:depth], "color")
        if raw is not None:
            return parse_color(raw)
    raise KeyError(f"Missing `color` across node chain {chain!r}")


def resolve_bg(rules: list[CssRule], chain: list[Node], base_bg: tuple[float, float, float]) -> tuple[float, float, float]:
    raw = resolve_direct_prop(rules, chain, "background-color")
    if raw is None:
        return base_bg
    rgb, alpha = parse_color(raw)
    return blend(rgb, alpha, base_bg)


def evaluate_css(combined_css: str) -> tuple[list[tuple[str, float, float]], list[tuple[str, float, float]]]:
    rules = parse_css_rules(combined_css)

    root_upd = node("ac-root", "ac-updates")
    root_hw = node("ac-root", "ac-hardware")
    root_opt = node("ac-root", "ac-optimize")
    scroll = node("ac-viewport-scroll")
    content = node("ac-content")
    upd_page = [root_upd, scroll, content, node("ac-tab-page", "ac-updates")]
    hw_page = [root_hw, scroll, content, node("ac-tab-page", "ac-hardware", "ac-hw-root")]
    opt_page = [root_opt, scroll, content, node("ac-tab-page", "ac-optimize")]
    hw_pane = node("ac-hw-pane")
    card = node("ac-card")
    upd_list_card = node("ac-card", "ac-list-card")
    cat_wrap = node("ac-cat-wrap")
    cat_btn = node("ac-cat-row-btn")
    cat_row = node("ac-row", "ac-cat-row", "ac-level-ok")
    opt_cat_row = node("ac-row", "ac-cat-row", "ac-row-compact")
    cat_items = node("ac-cat-items")
    row_text = node("ac-row-text")
    clean_rows = node("ac-clean-rows")
    speed_card = node("ac-card", "ac-speed-card")
    hw_card = node("ac-hw-card")
    hw_card_head = node("ac-hw-card-head")
    hw_fan_card = node("ac-hw-card", "ac-hw-fan-card")
    hw_fan_top = node("ac-hw-fan-top")
    hw_fan_meta_row = node()
    hw_power_row = node("ac-hw-power-row")
    hw_thermals = node("ac-hw-thermals")
    actions_row = node("ac-actions-row")
    hw_btn_row = node("ac-hw-btn-row")
    hw_pill_row = node("ac-hw-pill-row")
    hw_target_row = node("ac-hw-target-row")
    hw_slider_row = node("ac-hw-slider-row")
    hw_swatch_row = node("ac-hw-swatch-row")
    drawer = node("ac-drawer")
    drawer_body = node("ac-drawer-body")
    drawer_head_row = node("ac-drawer-head-row")
    hw_fan_chain = [*hw_page, hw_pane, drawer, drawer_body, hw_pane, hw_fan_card]
    hw_adv_pwr_card = [*hw_page, hw_pane, drawer, drawer_body, hw_card]

    card_bg = resolve_bg(rules, [*opt_page, card], MENU_BG)
    card_surface = CARD_BG if luminance(CARD_BG) > luminance(card_bg) else card_bg

    tabs_node = node("ac-tabs")
    tabs_bg = resolve_bg(rules, [root_upd, tabs_node], MENU_BG)
    subtabs_node = node("ac-hw-subtabs")
    subtabs_bg = resolve_bg(rules, [*hw_page, subtabs_node], MENU_BG)
    mode_strip_node = node("ac-hw-mode-strip")
    mode_strip_bg = resolve_bg(rules, [*hw_fan_chain, mode_strip_node], card_surface)
    confirm_node = node("ac-confirm-bar")
    confirm_bg = resolve_bg(rules, [*opt_page, card, confirm_node], card_surface)
    metric_node = node("ac-hw-metric")
    metric_bg = resolve_bg(rules, [*hw_page, hw_thermals, metric_node], MENU_BG)
    guard_node = node("ac-hw-card", "ac-hw-guard-card")
    guard_bg = resolve_bg(rules, [*hw_page, hw_pane, guard_node], MENU_BG)
    guard_clamp_node = node("ac-hw-card", "ac-hw-guard-card", "ac-hw-guard-clamping")
    guard_clamp_bg = resolve_bg(rules, [*hw_page, hw_pane, guard_clamp_node], MENU_BG)
    uncap_node = node("ac-hw-uncap")
    uncap_bg = resolve_bg(rules, [*hw_page, hw_pane, uncap_node], MENU_BG)
    uncap_confirm_bg = resolve_bg(rules, [*hw_page, hw_pane, uncap_node, confirm_node], uncap_bg)
    uncap_on_node = node("ac-hw-uncap", "ac-hw-uncapped-on")
    uncap_on_bg = resolve_bg(rules, [*hw_page, hw_pane, uncap_on_node], MENU_BG)
    uncap_on_confirm_bg = resolve_bg(rules, [*hw_page, hw_pane, uncap_on_node, confirm_node], uncap_on_bg)
    hw_notice_node = node("ac-hw-notice")
    hw_notice_bg = resolve_bg(rules, [*hw_page, hw_notice_node], MENU_BG)
    hw_err_node = node("ac-hw-err-banner")
    hw_err_bg = resolve_bg(rules, [*hw_page, hw_err_node], MENU_BG)
    hw_fb_node = node("ac-hw-feedback")
    hw_fb_bg = resolve_bg(rules, [*hw_page, hw_fb_node], MENU_BG)
    opt_fb_node = node("ac-opt-feedback")
    opt_err_node = node("ac-opt-feedback", "ac-opt-error")

    checks: list[tuple[str, float, float]] = []

    def check_actor(name: str, chain: list[Node], parent_bg: tuple[float, float, float], min_ratio: float = 4.5):
        fg_rgb, fg_a = resolve_color(rules, chain)
        g_dir = resolve_direct_prop(rules, chain, "background-gradient-direction")
        g_start = resolve_direct_prop(rules, chain, "background-gradient-start")
        g_end = resolve_direct_prop(rules, chain, "background-gradient-end")
        if g_dir is not None and g_dir.lower() != "none" and g_start and g_end:
            s_rgb, s_a = parse_color(g_start)
            e_rgb, e_a = parse_color(g_end)
            s_eff = blend(s_rgb, s_a, parent_bg) if s_a < 1.0 else s_rgb
            e_eff = blend(e_rgb, e_a, parent_bg) if e_a < 1.0 else e_rgb
            m_eff = tuple((s_eff[i] + e_eff[i]) / 2.0 for i in range(3))
            for stop_name, bg in (("start", s_eff), ("mid", m_eff), ("end", e_eff)):
                checks.append((f"{name} [{stop_name}]", contrast(blend(fg_rgb, fg_a, bg), bg), min_ratio))
        else:
            bg = resolve_bg(rules, chain, parent_bg)
            checks.append((name, contrast(blend(fg_rgb, fg_a, bg), bg), min_ratio))

    # 1. Primary navigation tabs & hardware sub-tabs (normal, :hover, :focus, :checked, :checked:hover, :checked:focus)
    for st_name, pseudos in (
        ("normal", ()), ("hover", ("hover",)), ("focus", ("focus",)),
        ("checked", ("checked",)), ("checked:hover", ("checked", "hover")), ("checked:focus", ("checked", "focus")),
    ):
        for tab_root, tab_cls in ((root_upd, "ac-tab-updates"), (root_hw, "ac-tab-hardware"), (root_opt, "ac-tab-optimize")):
            tab_btn = node("ac-tab", tab_cls, pseudos=pseudos)
            check_actor(f".{tab_cls} ({st_name})", [tab_root, tabs_node, tab_btn], tabs_bg)
            tab_bg = resolve_bg(rules, [tab_root, tabs_node, tab_btn], tabs_bg)
            check_actor(f".ac-tab-label ({tab_cls} {st_name})", [tab_root, tabs_node, tab_btn, node("ac-tab-inner"), node("ac-tab-label")], tab_bg)
        check_actor(f".ac-hw-subtab ({st_name})", [*hw_page, subtabs_node, node("ac-hw-subtab", pseudos=pseudos)], subtabs_bg)
        check_actor(f".ac-hw-sub-power ({st_name})", [*hw_page, subtabs_node, node("ac-hw-subtab", "ac-hw-sub-power", pseudos=pseudos)], subtabs_bg)
        check_actor(f".ac-hw-sub-lights ({st_name})", [*hw_page, subtabs_node, node("ac-hw-subtab", "ac-hw-sub-lights", pseudos=pseudos)], subtabs_bg)

    # 2. Secondary, accent, armed confirmation & fire/max action buttons inside their REAL intermediate containers!
    btn_states = (("normal", ()), ("hover", ("hover",)), ("active", ("active",)), ("focus", ("focus",)))
    for surf_name, container, surf_bg in (
        ("card", [*opt_page, card, actions_row], card_surface),
        ("speed-card", [*opt_page, speed_card, actions_row], card_surface),
        ("confirm", [*opt_page, card, confirm_node, actions_row], confirm_bg),
        ("drawer", [*opt_page, card, drawer, drawer_body, actions_row], card_surface),
    ):
        for st_name, ps in btn_states:
            check_actor(f".ac-button ({st_name}) on {surf_name}", [*container, node("ac-button", pseudos=ps)], surf_bg)
    for surf_name, container, surf_bg in (
        ("card", [*hw_page, hw_pane, hw_card, hw_btn_row], card_surface),
        ("uncap", [*hw_page, hw_pane, uncap_node, hw_btn_row], uncap_bg),
        ("uncap-confirm", [*hw_page, hw_pane, uncap_node, confirm_node, hw_btn_row], uncap_confirm_bg),
        ("uncap-on", [*hw_page, hw_pane, uncap_on_node, hw_btn_row], uncap_on_bg),
    ):
        for st_name, ps in btn_states:
            check_actor(f".ac-hw-btn ({st_name}) on {surf_name}", [*container, node("ac-hw-btn", pseudos=ps)], surf_bg)

    # Confirm Safe Clean (.ac-confirm-bar > .ac-actions-row > .ac-button.ac-button-accent) & Update All (.ac-upd-hero-top)
    upd_hero_warn = node("ac-card", "ac-upd-hero", "ac-level-warn")
    upd_hero_warn_bg = resolve_bg(rules, [*upd_page, upd_hero_warn], MENU_BG)
    for st_name, ps in btn_states:
        check_actor(
            f".ac-button-accent (Confirm Safe Clean) ({st_name})",
            [*opt_page, card, confirm_node, actions_row, node("ac-button", "ac-button-accent", pseudos=ps)],
            confirm_bg,
        )
        check_actor(
            f".ac-button-accent (Safe Clean) ({st_name})",
            [*opt_page, card, actions_row, node("ac-button", "ac-button-accent", pseudos=ps)],
            card_surface,
        )
        check_actor(
            f".ac-button-accent (Enable Speed Tuning) ({st_name})",
            [*opt_page, speed_card, actions_row, node("ac-button", "ac-button-accent", pseudos=ps)],
            card_surface,
        )
        check_actor(
            f".ac-button-accent (Update All) ({st_name})",
            [*upd_page, upd_hero_warn, node("ac-upd-hero-top"), node("ac-button", "ac-button-accent", pseudos=ps)],
            upd_hero_warn_bg,
        )

    # Confirm Deep Clean (.ac-confirm-bar > .ac-actions-row) & Confirm Aggressive Clean (.ac-drawer-body > .ac-actions-row)
    for surf_name, container, surf_bg in (
        ("confirm", [*opt_page, card, confirm_node, actions_row], confirm_bg),
        ("aggr-drawer", [*opt_page, card, drawer, drawer_body, actions_row], card_surface),
    ):
        for st_name, ps in btn_states:
            check_actor(
                f".ac-button-armed ({st_name}) on {surf_name}",
                [*container, node("ac-button", "ac-button-armed", pseudos=ps)],
                surf_bg,
            )

    # All MAX (.ac-hw-card > .ac-hw-btn-row), Max Power (.ac-hw-uncap > .ac-hw-btn-row) & Confirm Max Power (.ac-hw-uncap > .ac-confirm-bar > .ac-hw-btn-row)
    for st_name, ps in btn_states:
        check_actor(
            f".ac-hw-btn-fire (All MAX) ({st_name})",
            [*hw_page, hw_pane, hw_card, hw_btn_row, node("ac-hw-btn", "ac-hw-btn-fire", pseudos=ps)],
            card_surface,
        )
        check_actor(
            f".ac-hw-btn-fire (Max Power) ({st_name})",
            [*hw_page, hw_pane, uncap_node, hw_btn_row, node("ac-hw-btn", "ac-hw-btn-fire", pseudos=ps)],
            uncap_bg,
        )
        check_actor(
            f".ac-hw-btn-fire (Confirm Max Power) ({st_name})",
            [*hw_page, hw_pane, uncap_node, confirm_node, hw_btn_row, node("ac-hw-btn", "ac-hw-btn-fire", pseudos=ps)],
            uncap_confirm_bg,
        )
        check_actor(
            f".ac-hw-btn-fire (Max Power active) ({st_name})",
            [*hw_page, hw_pane, uncap_on_node, hw_btn_row, node("ac-hw-btn", "ac-hw-btn-fire", pseudos=ps)],
            uncap_on_bg,
        )

    # Fan mode strip, Apply / Applied buttons, Step buttons, Chips & Swatches (inside real .ac-hw-fan-card drawer hierarchy!)
    for st_name, ps in (
        ("normal", ()), ("hover", ("hover",)), ("focus", ("focus",)),
        ("checked", ("checked",)), ("checked:hover", ("checked", "hover")), ("checked:focus", ("checked", "focus")),
    ):
        check_actor(f".ac-hw-mode-btn ({st_name})", [*hw_fan_chain, mode_strip_node, node("ac-hw-mode-btn", pseudos=ps)], mode_strip_bg)
    for st_name, ps in (("checked", ("checked",)), ("checked:hover", ("checked", "hover")), ("checked:focus", ("checked", "focus"))):
        check_actor(
            f".ac-hw-mode-max ({st_name})",
            [*hw_fan_chain, mode_strip_node, node("ac-hw-mode-btn", "ac-hw-mode-max", pseudos=ps)],
            mode_strip_bg,
        )
    check_actor(
        ".ac-hw-mode-auto:checked",
        [*hw_fan_chain, mode_strip_node, node("ac-hw-mode-btn", "ac-hw-mode-auto", pseudos=("checked",))],
        mode_strip_bg,
    )

    for st_name, ps in btn_states:
        check_actor(f".ac-hw-apply-btn ({st_name})", [*hw_fan_chain, hw_target_row, node("ac-hw-apply-btn", pseudos=ps)], card_surface)
        check_actor(f".ac-hw-step-btn ({st_name})", [*hw_fan_chain, hw_slider_row, node("ac-hw-step-btn", pseudos=ps)], card_surface)
    for st_name, ps in (("normal", ()), ("hover", ("hover",)), ("focus", ("focus",))):
        check_actor(
            f".ac-hw-apply-done ({st_name})",
            [*hw_fan_chain, hw_target_row, node("ac-hw-apply-btn", "ac-hw-apply-done", pseudos=ps)],
            card_surface,
        )

    for surf_name, container, surf_bg in (
        ("card", [*hw_page, hw_pane, hw_card, hw_pill_row], card_surface),
        ("guard", [*hw_page, hw_pane, guard_node, hw_pill_row], guard_bg),
        ("guard-clamping", [*hw_page, hw_pane, guard_clamp_node, hw_pill_row], guard_clamp_bg),
    ):
        for st_name, ps in (("normal", ()), ("hover", ("hover",)), ("focus", ("focus",))):
            check_actor(f".ac-hw-chip ({st_name}) on {surf_name}", [*container, node("ac-hw-chip", pseudos=ps)], surf_bg)
        check_actor(
            f".ac-hw-chip-muted:checked on {surf_name}",
            [*container, node("ac-hw-chip", "ac-hw-chip-muted", pseudos=("checked",))],
            surf_bg,
        )
    for st_name, ps in (("checked", ("checked",)), ("checked:hover", ("checked", "hover")), ("checked:focus", ("checked", "focus"))):
        check_actor(f".ac-hw-chip ({st_name}) (Temp Guard)", [*hw_page, hw_pane, guard_node, hw_pill_row, node("ac-hw-chip", pseudos=ps)], guard_bg)
        check_actor(
            f".ac-hw-chip-cyan ({st_name})",
            [*hw_page, hw_pane, hw_card, hw_pill_row, node("ac-hw-chip", "ac-hw-chip-cyan", pseudos=ps)],
            card_surface,
        )

    for st_name, ps in (("normal", ()), ("hover", ("hover",)), ("focus", ("focus",)), ("checked", ("checked",))):
        check_actor(f".ac-hw-swatch ({st_name})", [*hw_page, hw_pane, hw_card, hw_swatch_row, node("ac-hw-swatch", pseudos=ps)], card_surface)
    check_actor(".ac-hw-sensor-chip", [*hw_page, hw_pane, hw_card, node("ac-hw-sensor-chip")], card_surface)

    # 3. Updates hero (heroReasonLbl is direct child of .ac-upd-hero per tab-updates.js:44-45!), notices, chips & tags
    for lv in ("ok", "warn", "bad", "cyan"):
        hero_node = node("ac-card", "ac-upd-hero", f"ac-level-{lv}")
        hero_bg = resolve_bg(rules, [*upd_page, hero_node], MENU_BG)
        for cls in ("ac-upd-title", "ac-upd-sub"):
            check_actor(f".{cls} on hero-{lv}", [*upd_page, hero_node, node("ac-upd-hero-top"), node("ac-upd-hero-text"), node(cls)], hero_bg)
        check_actor(f".ac-upd-reason on hero-{lv}", [*upd_page, hero_node, node("ac-upd-reason")], hero_bg)

    for lv in ("warn", "bad"):
        n_node = node("ac-notice", f"ac-level-{lv}")
        n_bg = resolve_bg(rules, [*upd_page, n_node], MENU_BG)
        check_actor(f".ac-notice-title on {lv} (inherited)", [*upd_page, n_node, node("ac-notice-body"), node("ac-notice-title")], n_bg)
        check_actor(f".ac-notice-text on {lv}", [*upd_page, n_node, node("ac-notice-body"), node("ac-notice-text")], n_bg)

    for lv in ("ok", "warn", "bad", "idle"):
        chip_node = node("ac-chip", f"ac-level-{lv}")
        speed_chip_chain = [*opt_page, speed_card, node("ac-row-top"), chip_node]
        speed_chip_bg = resolve_bg(rules, speed_chip_chain, card_surface)
        check_actor(f".ac-chip.ac-level-{lv} (speed)", speed_chip_chain, card_surface)
        check_actor(f".ac-chip-label.ac-level-{lv} (speed)", [*speed_chip_chain, node("ac-chip-label")], speed_chip_bg)
    for lv in ("ok", "warn", "bad"):
        check_actor(f".ac-tag.ac-level-{lv}", [*opt_page, card, node("ac-gauge-hero-sm"), node("ac-gauge-info"), node("ac-gauge-title"), node("ac-tag", f"ac-level-{lv}")], card_surface)

    # 4. Drawers (normal, :hover, :focus, :checked) in Updates, Optimize AND Hardware tabs!
    for d_name, ps in (("normal", ()), ("hover", ("hover",)), ("focus", ("focus",)), ("checked", ("checked",))):
        d_node = node("ac-drawer-head", pseudos=ps)
        d_bg = resolve_bg(rules, [*opt_page, card, drawer, d_node], card_surface)
        for cls in ("ac-drawer-title", "ac-drawer-summary", "ac-drawer-chev"):
            check_actor(f".{cls} ({d_name})", [*opt_page, card, drawer, d_node, drawer_head_row, node(cls)], d_bg)
            check_actor(f".{cls} (upd {d_name})", [*upd_page, drawer, d_node, drawer_head_row, node(cls)], d_bg)
            check_actor(f".{cls} (hw {d_name})", [*hw_page, hw_pane, drawer, d_node, drawer_head_row, node(cls)], d_bg)
    for st_name, ps in btn_states:
        check_actor(f".ac-button ({st_name}) on upd-drawer", [*upd_page, drawer, drawer_body, actions_row, node("ac-button", pseudos=ps)], card_surface)

    # 5. Updates tab category rows, chips & chip labels across ALL status levels & button states (R13-12..R16-08)
    for lv in ("ok", "warn", "bad", "idle"):
        lv_row = node("ac-row", "ac-cat-row", f"ac-level-{lv}")
        chip_node = node("ac-chip", f"ac-level-{lv}")
        for st_name, ps in (("normal", ()), ("hover", ("hover",)), ("focus", ("focus",))):
            btn_st = node("ac-cat-row-btn", pseudos=ps)
            btn_bg = resolve_bg(rules, [*upd_page, upd_list_card, cat_wrap, btn_st], card_surface)
            row_bg = resolve_bg(rules, [*upd_page, upd_list_card, cat_wrap, btn_st, lv_row], btn_bg)
            suffix = "" if (lv == "ok" and st_name == "normal") else f" {lv} {st_name}"
            check_actor(f".ac-row-name (updates{suffix})", [*upd_page, upd_list_card, cat_wrap, btn_st, lv_row, row_text, node("ac-row-name")], row_bg)
            check_actor(f".ac-row-detail (updates{suffix})", [*upd_page, upd_list_card, cat_wrap, btn_st, lv_row, row_text, node("ac-row-detail")], row_bg)
            check_actor(f".ac-cat-chev (updates{suffix})", [*upd_page, upd_list_card, cat_wrap, btn_st, lv_row, node("ac-cat-chev")], row_bg)
            chip_chain = [*upd_page, upd_list_card, cat_wrap, btn_st, lv_row, chip_node]
            chip_bg = resolve_bg(rules, chip_chain, row_bg)
            chip_suf = "" if st_name == "normal" else f" {st_name}"
            check_actor(f".ac-chip.ac-level-{lv} (updates{chip_suf})", chip_chain, row_bg)
            check_actor(f".ac-chip-label.ac-level-{lv} (updates{chip_suf})", [*chip_chain, node("ac-chip-label")], chip_bg)
    check_actor(".ac-row-item (updates)", [*upd_page, upd_list_card, cat_wrap, cat_items, node("ac-row-item")], card_surface)
    check_actor(".ac-row-more (updates)", [*upd_page, upd_list_card, cat_wrap, cat_items, node("ac-row-more")], card_surface)
    check_actor(".ac-muted (updates)", [*upd_page, upd_list_card, node("ac-muted")], card_surface)

    # 6. Optimize tab gauges, rows, chips & chip labels across interactive row-button states (R14-08..R16-08)
    check_actor(".ac-ring-unit", [*opt_page, card, node("ac-gauge-hero-sm"), node("ac-ring-stack", "ac-ring-md-stack"), node("ac-ring-center"), node("ac-ring-unit")], card_surface)
    check_actor(".ac-ring-pct", [*opt_page, card, node("ac-gauge-hero-sm"), node("ac-ring-stack", "ac-ring-md-stack"), node("ac-ring-center"), node("ac-ring-pct")], card_surface)
    check_actor(".ac-gauge-label", [*opt_page, card, node("ac-gauge-hero-sm"), node("ac-gauge-info"), node("ac-gauge-title"), node("ac-gauge-label")], card_surface)
    check_actor(".ac-gauge-reset", [*opt_page, card, node("ac-gauge-hero-sm"), node("ac-gauge-info"), node("ac-gauge-reset")], card_surface)
    check_actor(".ac-row-detail (optimize hero)", [*opt_page, card, node("ac-gauge-hero-sm"), node("ac-gauge-info"), node("ac-row-detail")], card_surface)
    check_actor(".ac-extra-label", [*opt_page, card, node("ac-extra-head"), node("ac-extra-label")], card_surface)
    check_actor(".ac-extra-value", [*opt_page, card, node("ac-extra-head"), node("ac-extra-value")], card_surface)
    check_actor(".ac-section-aside", [*opt_page, card, node("ac-row-top"), node("ac-section-aside")], card_surface)
    for st_name, ps in (("normal", ()), ("hover", ("hover",)), ("focus", ("focus",))):
        btn_st = node("ac-cat-row-btn", pseudos=ps)
        btn_bg = resolve_bg(rules, [*opt_page, card, clean_rows, cat_wrap, btn_st], card_surface)
        row_bg = resolve_bg(rules, [*opt_page, card, clean_rows, cat_wrap, btn_st, opt_cat_row], btn_bg)
        suffix = "" if st_name == "normal" else f" {st_name}"
        check_actor(f".ac-row-name (optimize{suffix})", [*opt_page, card, clean_rows, cat_wrap, btn_st, opt_cat_row, row_text, node("ac-row-name")], row_bg)
        check_actor(f".ac-row-detail (optimize{suffix})", [*opt_page, card, clean_rows, cat_wrap, btn_st, opt_cat_row, row_text, node("ac-row-detail")], row_bg)
        for lv in ("ok", "warn", "bad", "idle"):
            chip_node = node("ac-chip", f"ac-level-{lv}")
            opt_chip_chain = [*opt_page, card, clean_rows, cat_wrap, btn_st, opt_cat_row, chip_node]
            opt_chip_bg = resolve_bg(rules, opt_chip_chain, row_bg)
            check_actor(f".ac-chip.ac-level-{lv} (optimize{suffix})", opt_chip_chain, row_bg)
            check_actor(f".ac-chip-label.ac-level-{lv} (optimize{suffix})", [*opt_chip_chain, node("ac-chip-label")], opt_chip_bg)
    check_actor(".ac-row-item (optimize)", [*opt_page, card, clean_rows, cat_wrap, cat_items, node("ac-row-item")], card_surface)
    check_actor(".ac-row-detail (speed)", [*opt_page, speed_card, node("ac-row-detail")], card_surface)
    check_actor(".ac-kv-key", [*opt_page, speed_card, drawer, drawer_body, node("ac-kv-row"), node("ac-kv-key")], card_surface)
    check_actor(".ac-kv-val", [*opt_page, speed_card, drawer, drawer_body, node("ac-kv-row"), node("ac-kv-val")], card_surface)
    check_actor(".ac-muted (optimize)", [*opt_page, card, node("ac-muted")], card_surface)

    # 7. Hardware tab cards, fan cards, power rows & alerts under exact real St actor ancestry (R13-12..R15-09)
    check_actor(".ac-hw-card-title", [*hw_page, hw_pane, hw_card, hw_card_head, node("ac-hw-card-title")], card_surface)
    check_actor(".ac-hw-card-sub", [*hw_page, hw_pane, hw_card, hw_card_head, node("ac-hw-card-sub")], card_surface)
    check_actor(".ac-hw-card-title (guard)", [*hw_page, hw_pane, guard_node, hw_card_head, node("ac-hw-card-title")], guard_bg)
    check_actor(".ac-hw-card-title (guard-clamping)", [*hw_page, hw_pane, guard_clamp_node, hw_card_head, node("ac-hw-card-title")], guard_clamp_bg)
    check_actor(".ac-hw-card-title (uncap)", [*hw_page, hw_pane, uncap_node, hw_card_head, node("ac-hw-card-title")], uncap_bg)
    check_actor(".ac-hw-card-title (uncap-on)", [*hw_page, hw_pane, uncap_on_node, hw_card_head, node("ac-hw-card-title")], uncap_on_bg)
    check_actor(".ac-hw-card-sub (uncap)", [*hw_page, hw_pane, uncap_node, hw_card_head, node("ac-hw-card-sub")], uncap_bg)
    check_actor(".ac-hw-notice-text on fan-card", [*hw_page, hw_pane, hw_card, node("ac-hw-notice-text")], card_surface)
    check_actor(".ac-hw-fan-name", [*hw_fan_chain, hw_fan_top, node("ac-hw-fan-name")], card_surface)
    check_actor(".ac-hw-fan-rpm", [*hw_fan_chain, hw_fan_top, node("ac-hw-fan-rpm")], card_surface)
    check_actor(".ac-hw-fan-meta", [*hw_fan_chain, hw_fan_meta_row, node("ac-hw-fan-meta")], card_surface)
    check_actor(".ac-hw-flag-chip", [*hw_fan_chain, hw_fan_meta_row, node("ac-hw-flag-chip")], card_surface)
    check_actor(".ac-hw-target-label", [*hw_fan_chain, hw_target_row, node("ac-hw-target-label")], card_surface)
    # Performance Advanced Power Tuning rows: .ac-hw-power-row > .ac-hw-card-head > (.ac-hw-power-label, .ac-hw-power-val) (performance.js:151-156)
    check_actor(".ac-hw-power-label (adv-power)", [*hw_adv_pwr_card, hw_power_row, hw_card_head, node("ac-hw-power-label")], card_surface)
    check_actor(".ac-hw-power-val (adv-power)", [*hw_adv_pwr_card, hw_power_row, hw_card_head, node("ac-hw-power-val")], card_surface)
    # Lighting Brightness row: .ac-hw-power-row > (.ac-hw-power-label, .ac-hw-power-val) (lighting.js:112-114)
    check_actor(".ac-hw-power-label", [*hw_page, hw_pane, hw_card, hw_power_row, node("ac-hw-power-label")], card_surface)
    check_actor(".ac-hw-power-val", [*hw_page, hw_pane, hw_card, hw_power_row, node("ac-hw-power-val")], card_surface)
    # Performance Power Mode card head: .ac-hw-card-head > .ac-hw-power-val (performance.js:49-51)
    check_actor(".ac-hw-power-val (card-head)", [*hw_page, hw_pane, hw_card, hw_card_head, node("ac-hw-power-val")], card_surface)

    check_actor(".ac-hw-card-sub on guard-clamping", [*hw_page, hw_pane, guard_clamp_node, node("ac-hw-card-sub")], guard_clamp_bg)
    check_actor(".ac-hw-card-sub on uncap-on", [*hw_page, hw_pane, uncap_on_node, node("ac-hw-card-sub")], uncap_on_bg)
    check_actor(".ac-opt-warn-note on confirm-bar", [*opt_page, card, confirm_node, node("ac-opt-warn-note")], confirm_bg)
    check_actor(".ac-opt-warn-note in aggr-drawer", [*opt_page, card, drawer, drawer_body, node("ac-opt-warn-note")], card_surface)
    check_actor(".ac-opt-warn-note in uncap confirm", [*hw_page, hw_pane, uncap_node, confirm_node, node("ac-opt-warn-note")], uncap_confirm_bg)
    check_actor(".ac-opt-warn-note in uncap-on confirm", [*hw_page, hw_pane, uncap_on_node, confirm_node, node("ac-opt-warn-note")], uncap_on_confirm_bg)
    check_actor(".ac-opt-feedback", [*opt_page, speed_card, opt_fb_node], card_surface)
    check_actor(".ac-opt-feedback.ac-opt-error", [*opt_page, speed_card, opt_err_node], card_surface)
    check_actor(".ac-hw-feedback", [*hw_page, hw_fb_node], MENU_BG)
    check_actor(".ac-hw-notice-title", [*hw_page, hw_notice_node, node("ac-hw-notice-title")], hw_notice_bg)
    check_actor(".ac-hw-notice-text", [*hw_page, hw_notice_node, node("ac-hw-notice-text")], hw_notice_bg)
    for st_name, ps in btn_states:
        check_actor(f".ac-hw-apply-btn on hw-notice ({st_name})", [*hw_page, hw_notice_node, node("ac-hw-apply-btn", pseudos=ps)], hw_notice_bg)
    check_actor(".ac-hw-err-text", [*hw_page, hw_err_node, node("ac-hw-err-text")], hw_err_bg)
    check_actor(".ac-hw-err-close", [*hw_page, hw_err_node, node("ac-hw-err-close")], hw_err_bg)
    check_actor(".ac-hw-metric-key", [*hw_page, hw_thermals, metric_node, node("ac-hw-metric-key")], metric_bg)
    check_actor(".ac-hw-metric-val (inherited)", [*hw_page, hw_thermals, metric_node, node("ac-hw-metric-val")], metric_bg)
    check_actor(".ac-hw-metric-sub", [*hw_page, hw_thermals, metric_node, node("ac-hw-metric-sub")], metric_bg)
    # Guard badges live inside .ac-hw-guard-card > .ac-hw-card-head > .ac-hw-guard-badge (cooling.js:54-59)!
    check_actor(".ac-hw-guard-badge on guard", [*hw_page, hw_pane, guard_node, hw_card_head, node("ac-hw-guard-badge")], guard_bg)
    check_actor(".ac-hw-guard-badge-ok on guard", [*hw_page, hw_pane, guard_node, hw_card_head, node("ac-hw-guard-badge", "ac-hw-guard-badge-ok")], guard_bg)
    check_actor(".ac-hw-guard-badge-hot on guard-clamping", [*hw_page, hw_pane, guard_clamp_node, hw_card_head, node("ac-hw-guard-badge", "ac-hw-guard-badge-hot")], guard_clamp_bg)

    footer = node("ac-footer")
    for tab_name, tab_root in (("updates", root_upd), ("hardware", root_hw), ("optimize", root_opt)):
        check_actor(f".ac-footer-status ({tab_name})", [tab_root, footer, node("ac-footer-status")], MENU_BG)
        for mod in ("ac-footer-busy", "ac-footer-ok", "ac-footer-warn"):
            check_actor(f".ac-footer-status.{mod} ({tab_name})", [tab_root, footer, node("ac-footer-status", mod)], MENU_BG)
        for st_name, ps in (("normal", ()), ("hover", ("hover",)), ("focus", ("focus",))):
            ref_btn = node("ac-refresh", pseudos=ps)
            check_actor(f".ac-refresh ({tab_name} {st_name})", [tab_root, footer, ref_btn], MENU_BG)
            ref_bg = resolve_bg(rules, [tab_root, footer, ref_btn], MENU_BG)
            check_actor(f".ac-refresh-label ({tab_name} {st_name})", [tab_root, footer, ref_btn, node("ac-refresh-inner"), node("ac-refresh-label")], ref_bg)

    failed = [c for c in checks if c[1] < c[2]]
    return checks, failed


def run_self_test(base_css: str) -> int:
    """In-memory negative-control suite proving real compound/descendant/:focus/inherited CSS matching."""
    cases = [
        (
            "Single-class .ac-hw-btn-fire foreground matches gradient-start (#b83c07)",
            base_css + "\n.ac-hw-btn-fire { color: #b83c07; }\n",
            ".ac-hw-btn-fire (All MAX) (normal) [start]",
        ),
        (
            "Single-class .ac-button-accent foreground matches gradient-start (#145cc0)",
            base_css + "\n.ac-button-accent { color: #145cc0; }\n",
            ".ac-button-accent (Confirm Safe Clean) (normal) [start]",
        ),
        (
            "Compound selector .ac-button.ac-button-accent { color: #145cc0; } (R10-08)",
            base_css + "\n.ac-button.ac-button-accent { color: #145cc0; }\n",
            ".ac-button-accent (Confirm Safe Clean) (normal) [start]",
        ),
        (
            "Descendant+compound selector .ac-root .ac-hw-btn.ac-hw-btn-fire { color: #b83c07; } (R10-08)",
            base_css + "\n.ac-root .ac-hw-btn.ac-hw-btn-fire { color: #b83c07; }\n",
            ".ac-hw-btn-fire (All MAX) (normal) [start]",
        ),
        (
            ":focus pseudo-class override .ac-button-accent:focus { color: #145cc0; } (R10-08)",
            base_css + "\n.ac-button-accent:focus { color: #145cc0; }\n",
            ".ac-button-accent (Confirm Safe Clean) (focus) [start]",
        ),
        (
            "Intermediate child combinator .ac-actions-row > .ac-button.ac-button-accent:focus { color: #145cc0; } (R11-08)",
            base_css + "\n.ac-actions-row > .ac-button.ac-button-accent:focus { color: #145cc0; }\n",
            ".ac-button-accent (Confirm Safe Clean) (focus) [start]",
        ),
        (
            "Intermediate uncap card .ac-hw-uncap .ac-hw-btn-fire { color: #b83c07; } (R11-08)",
            base_css + "\n.ac-hw-uncap .ac-hw-btn-fire { color: #b83c07; }\n",
            ".ac-hw-btn-fire (Max Power) (normal) [start]",
        ),
        (
            "Same-rule !important preservation .ac-button-accent { color: #145cc0 !important; color: #ffffff; } (R11-08)",
            base_css + "\n.ac-button-accent { color: #145cc0 !important; color: #ffffff; }\n",
            ".ac-button-accent (Confirm Safe Clean) (normal) [start]",
        ),
        (
            "Inherited parent .ac-root { color: #3a3a40; } breaks child without own color:",
            base_css + "\n.ac-root { color: #3a3a40; }\n",
            ".ac-notice-title on warn (inherited)",
        ),
        (
            "Low-alpha rgba(255,255,255,0.25) foreground fails after alpha-compositing",
            base_css + "\n.ac-button-accent { color: rgba(255, 255, 255, 0.25); }\n",
            ".ac-button-accent (Confirm Safe Clean) (normal) [start]",
        ),
        (
            "Aggressive drawer warning .ac-drawer-body > .ac-opt-warn-note { color: transparent; } (R12-10)",
            base_css + "\n.ac-drawer-body > .ac-opt-warn-note { color: transparent; }\n",
            ".ac-opt-warn-note in aggr-drawer",
        ),
        (
            "Hardware Max Power warning .ac-hw-uncap .ac-opt-warn-note { color: transparent; } (R12-10)",
            base_css + "\n.ac-hw-uncap .ac-opt-warn-note { color: transparent; }\n",
            ".ac-opt-warn-note in uncap confirm",
        ),
        (
            "Hardware page root .ac-hardware .ac-hw-btn-fire { color: transparent; } (R12-10)",
            base_css + "\n.ac-hardware .ac-hw-btn-fire { color: transparent; }\n",
            ".ac-hw-btn-fire (All MAX) (normal) [start]",
        ),
        (
            "Hardware fan RPM .ac-hardware .ac-hw-fan-rpm { color: transparent; } (R13-12)",
            base_css + "\n.ac-hardware .ac-hw-fan-rpm { color: transparent; }\n",
            ".ac-hw-fan-rpm",
        ),
        (
            "Hardware power value .ac-hardware .ac-hw-power-val { color: transparent; } (R13-12)",
            base_css + "\n.ac-hardware .ac-hw-power-val { color: transparent; }\n",
            ".ac-hw-power-val",
        ),
        (
            "Active-tab root .ac-root.ac-hardware .ac-hw-btn-fire { color: transparent; } (R13-12)",
            base_css + "\n.ac-root.ac-hardware .ac-hw-btn-fire { color: transparent; }\n",
            ".ac-hw-btn-fire (All MAX) (normal) [start]",
        ),
        (
            "Active-tab root .ac-root.ac-optimize .ac-button-armed { color: transparent; } (R13-12)",
            base_css + "\n.ac-root.ac-optimize .ac-button-armed { color: transparent; }\n",
            ".ac-button-armed (normal) on confirm",
        ),
        (
            "Updates detail .ac-updates .ac-row-detail { color: transparent; } (R13-12)",
            base_css + "\n.ac-updates .ac-row-detail { color: transparent; }\n",
            ".ac-row-detail (updates)",
        ),
        (
            "Advanced Power Tuning .ac-hw-power-row > .ac-hw-card-head > .ac-hw-power-val { color: transparent; } (R14-08)",
            base_css + "\n.ac-hw-power-row > .ac-hw-card-head > .ac-hw-power-val { color: transparent; }\n",
            ".ac-hw-power-val (adv-power)",
        ),
        (
            "Thermal Guard badge .ac-hw-guard-card .ac-hw-card-head > .ac-hw-guard-badge { color: transparent; } (R14-08)",
            base_css + "\n.ac-hw-guard-card .ac-hw-card-head > .ac-hw-guard-badge { color: transparent; }\n",
            ".ac-hw-guard-badge on guard",
        ),
        (
            "Optimize cleanup row button .ac-optimize .ac-cat-row-btn .ac-row-detail { color: transparent; } (R14-08)",
            base_css + "\n.ac-optimize .ac-cat-row-btn .ac-row-detail { color: transparent; }\n",
            ".ac-row-detail (optimize)",
        ),
        (
            "Updates hero direct reason .ac-upd-hero > .ac-upd-reason { color: transparent; } (R14-08)",
            base_css + "\n.ac-upd-hero > .ac-upd-reason { color: transparent; }\n",
            ".ac-upd-reason on hero-ok",
        ),
        (
            "Updates compound row .ac-updates .ac-row.ac-cat-row .ac-row-detail { color: transparent; } (R14-08)",
            base_css + "\n.ac-updates .ac-row.ac-cat-row .ac-row-detail { color: transparent; }\n",
            ".ac-row-detail (updates)",
        ),
        (
            "Fan card flag chip .ac-hw-fan-card .ac-hw-flag-chip { color: transparent; } (R14-08)",
            base_css + "\n.ac-hw-fan-card .ac-hw-flag-chip { color: transparent; }\n",
            ".ac-hw-flag-chip",
        ),
        (
            "Updates warn row .ac-updates .ac-row.ac-cat-row.ac-level-warn .ac-row-detail { color: transparent; } (R15-09)",
            base_css + "\n.ac-updates .ac-row.ac-cat-row.ac-level-warn .ac-row-detail { color: transparent; }\n",
            ".ac-row-detail (updates warn normal)",
        ),
        (
            "Updates bad row .ac-updates .ac-row.ac-cat-row.ac-level-bad .ac-row-detail { color: transparent; } (R15-09)",
            base_css + "\n.ac-updates .ac-row.ac-cat-row.ac-level-bad .ac-row-detail { color: transparent; }\n",
            ".ac-row-detail (updates bad normal)",
        ),
        (
            "Optimize chip label .ac-optimize .ac-chip > .ac-chip-label { color: transparent; } (R15-09)",
            base_css + "\n.ac-optimize .ac-chip > .ac-chip-label { color: transparent; }\n",
            ".ac-chip-label.ac-level-ok (optimize)",
        ),
        (
            "Optimize row hover .ac-optimize .ac-cat-row-btn:hover .ac-row-detail { color: transparent; } (R15-09)",
            base_css + "\n.ac-optimize .ac-cat-row-btn:hover .ac-row-detail { color: transparent; }\n",
            ".ac-row-detail (optimize hover)",
        ),
        (
            "Clamping guard title .ac-hw-guard-card.ac-hw-guard-clamping .ac-hw-card-title { color: transparent; } (R15-09)",
            base_css + "\n.ac-hw-guard-card.ac-hw-guard-clamping .ac-hw-card-title { color: transparent; }\n",
            ".ac-hw-card-title (guard-clamping)",
        ),
        (
            "Optimize hovered chip label .ac-optimize .ac-cat-row-btn:hover .ac-chip > .ac-chip-label { color: transparent; } (R16-08)",
            base_css + "\n.ac-optimize .ac-cat-row-btn:hover .ac-chip > .ac-chip-label { color: transparent; }\n",
            ".ac-chip-label.ac-level-ok (optimize hover)",
        ),
        (
            "Updates focused chip label .ac-updates .ac-cat-row-btn:focus .ac-chip > .ac-chip-label { color: transparent; } (R16-08)",
            base_css + "\n.ac-updates .ac-cat-row-btn:focus .ac-chip > .ac-chip-label { color: transparent; }\n",
            ".ac-chip-label.ac-level-ok (updates focus)",
        ),
    ]

    passed = 0
    for desc, mutated_css, expected_failed_check in cases:
        _, failed = evaluate_css(mutated_css)
        failed_map = {name: ratio for name, ratio, _ in failed}
        if expected_failed_check not in failed_map:
            print(
                f"FAIL self-test ({desc}): expected {expected_failed_check!r} to fail, got {list(failed_map)[:6]}",
                file=sys.stderr,
            )
            return 1
        print(f"PASS self-test: {desc} -> caught {expected_failed_check} ({failed_map[expected_failed_check]:.2f}:1)")
        passed += 1

    checks, failed = evaluate_css(base_css)
    if failed:
        print(f"FAIL self-test (live CSS positive control): {len(failed)} unexpected failures", file=sys.stderr)
        return 1
    passed += 1
    print(f"PASS self-test: live stylesheets pass all {len(checks)} checks")
    print(f"contrast-check --self-test: {passed} passed, 0 failed")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="WCAG 2.1 AA contrast gate for AI Fedora Control Center.")
    parser.add_argument("--self-test", action="store_true", help="Run in-memory negative/positive self-test suite.")
    args = parser.parse_args()

    combined_css = "\n".join(p.read_text(encoding="utf-8") for p in CSS_FILES)
    if args.self_test:
        return run_self_test(combined_css)

    checks, failed = evaluate_css(combined_css)
    worst_check = min(checks, key=lambda x: x[1])
    for name, ratio, req in failed:
        print(f"FAIL {name}: {ratio:.2f}:1 < {req:.1f}:1", file=sys.stderr)
    if failed:
        print(f"contrast-check: {len(checks) - len(failed)} passed, {len(failed)} failed", file=sys.stderr)
        return 1
    print(f"contrast-check: {len(checks)} passed, 0 failed (min={worst_check[1]:.2f}:1 on {worst_check[0]})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
