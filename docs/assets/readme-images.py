#!/usr/bin/env python3
"""Draws the README images of jig into the folder of this script, as WebP.

    python3 docs/assets/readme-images.py ART CHROME

ART is the folder of the design assets (not kept here): fuentes/geist.woff2, fuentes/geist-mono.woff2,
r3/arbol/libre-caslon-display-400.woff2,
r3/arbol/roble-tinta.webp and mascotas/ardilla/mascota.svg.
CHROME is a headless Chrome. It also needs cwebp.

The logo is jig-logo.svg and the short mark jig-simbolo.svg (jig-simbolo-16.svg at 16 px), all in this
folder. The squirrel is the mascot, a character in the pictures and never part of the logo: it is read from
ART, mascotas/ardilla/mascota.svg.

The fonts are under the SIL Open Font License and are only drawn into the pictures, never copied. The oak
is "The Wotton Oak" by J. G. Strutt (1830), public domain. The terminal lines are output of jig 243 on a
small Python demo project, trimmed.
"""
import base64
import os
import subprocess
import sys
import tempfile

OUT = os.path.dirname(os.path.abspath(__file__))
SANS, MONO, SERIF = "Geist", "Mono", "Caslon"
BG, INK, SOFT, BLUE = "#1e231f", "#e2e7e0", "#b9c2b7", "#93aef0"
RED, GREEN, TERM, EDGE = "#ff8f7e", "#6fd09a", "#121314", "#3a423b"
C = dict(bg=BG, ink=INK, soft=SOFT, accent=BLUE, red=RED, green=GREEN, term=TERM, tink=INK, tsoft=SOFT,
         tred=RED, tgreen=GREEN, tline=EDGE, line=EDGE)
ART = ""


def asset(path):
    with open(os.path.join(ART, path), "rb") as f:
        return f.read()


def data(path, mime):
    return f"data:{mime};base64," + base64.b64encode(asset(path)).decode()


def esc(s):
    return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def text(x, y, s, size, fill, weight=400, anchor="start", extra=""):
    return (f'<text x="{x}" y="{y}" font-family="{SANS}" font-size="{size}" font-weight="{weight}" '
            f'fill="{fill}" text-anchor="{anchor}" {extra}>{esc(s)}</text>')


def mono(x, y, s, size, fill, weight=400, anchor="start"):
    # textLength pins the width, so a wider fallback font cannot push a line out of its box.
    return (f'<text x="{x}" y="{y}" font-family="{MONO}" font-size="{size}" font-weight="{weight}" fill="{fill}" '
            f'text-anchor="{anchor}" textLength="{round(len(s) * size * 0.6)}" lengthAdjust="spacingAndGlyphs" '
            f'xml:space="preserve">{esc(s)}</text>')


def rect(x, y, w, h, fill, r=10, stroke="none", sw=1.5):
    return f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{r}" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>'


def path(d, stroke, sw=3, dash=""):
    dash = f' stroke-dasharray="{dash}"' if dash else ""
    return f'<path d="{d}" fill="none" stroke="{stroke}" stroke-width="{sw}" stroke-linecap="round" stroke-linejoin="round"{dash}/>'


def add(art, **attrs):
    """An SVG with these attributes added to its root."""
    added = " ".join(f'{k}="{v}"' for k, v in attrs.items())
    return art.replace("<svg ", f"<svg {added} ", 1)


def own(name, **attrs):
    with open(os.path.join(OUT, name), encoding="utf-8") as f:
        return add(f.read(), **attrs)


def symbol(x, y, size, ink):
    return own("jig-simbolo.svg", x=x, y=y, width=size, height=size, color=ink)


def squirrel(x, y, size):
    """The mascot; the dot it holds takes the blue of the trunk."""
    return add(asset("mascotas/ardilla/mascota.svg").decode(), x=x, y=y, width=size, height=size, color=INK,
               style=f"--cobalto:{BLUE}")


def logo():
    """jig-logo.svg with the j moved toward the word: the space between them is the width of the j.
    The file is not changed."""
    art = own("jig-logo.svg")
    for old, new in (('viewBox="0 30 438 230"', 'viewBox="62 30 376 230"'),
                     ('transform="translate(0 40) scale(2.5)"', 'transform="translate(62 40) scale(2.5)"')):
        assert art.count(old) == 1, old
        art = art.replace(old, new)
    return art


def svg(w, h, body, c):
    return (f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}">'
            + rect(0, 0, w, h, c["bg"], 16) + "".join(body) + "</svg>")


def node(c, x, y, n, kind="plain"):
    """A change on the trunk: a ring on the line, with its number under it."""
    edge = {"green": c["green"], "red": c["red"]}.get(kind, c["accent"])
    fill = c["accent"] if kind == "new" else c["bg"]
    label = edge if kind in ("green", "red") else c["ink"]
    return (f'<circle cx="{x}" cy="{y}" r="11" fill="{fill}" stroke="{edge}" stroke-width="3.4"/>'
            + mono(x, y + 35, f"@{n}", 17, label, 700, "middle"))


def chip(c, x, y, label, fill=None, w=None):
    w = w or len(label) * 9.6 + 24
    return rect(x - w / 2, y, w, 28, c["term"], 4, fill or c["line"]) + mono(x, y + 19, label, 15, c["ink"], 600, "middle")


def terminal(c, x, y, w, lines, size=17):
    """lines: (text, colour key)."""
    step = round(size * 1.55)
    out = [rect(x, y, w, len(lines) * step + 30, c["term"], 10, c["tline"])]
    for i, (s, key) in enumerate(lines):
        assert len(s) * size * 0.6 <= w - 36, s
        out.append(mono(x + 18, y + 30 + i * step, s, size, c[key]))
    return "".join(out)


def header(c, n, title, sub):
    return [f'<circle cx="58" cy="54" r="19" fill="none" stroke="{c["accent"]}" stroke-width="3.4"/>',
            mono(58, 61, str(n), 19, c["accent"], 700, "middle"),
            f'<text x="94" y="58" font-family="{SERIF}" font-size="39" fill="{c["ink"]}">{esc(title)}</text>',
            text(94, 88, sub, 18, c["soft"]), symbol(918, 30, 50, c["ink"])]


def cover():
    def tag(x, y, n, who, what, cls=""):
        return f'<p class="r {cls}" style="left:{x}px;top:{y}px"><b class="n">@{n}</b> <b>{who}</b> {what}</p>'

    oak = data("r3/arbol/roble-tinta.webp", "image/webp")
    return f"""<style>
.c{{position:relative;width:1280px;height:600px;background:{BG};border-radius:16px;overflow:hidden;color:{INK}}}
.t{{position:absolute;left:560px;top:-6px;width:760px;height:613px;background:#4f6354;-webkit-mask:url({oak}) center/contain no-repeat}}
.m>svg{{position:absolute;left:64px;top:58px;width:168px;height:auto;color:{INK}}}
h1{{position:absolute;left:62px;top:196px;font:400 74px/1.06 Caslon;letter-spacing:-.01em}}
.s{{position:absolute;left:64px;top:462px;width:500px;font-size:20px;line-height:1.5;color:{SOFT}}}
.r{{position:absolute;font-size:15px;line-height:26px;padding:0 9px;background:{BG};border-radius:4px;color:{SOFT};white-space:nowrap}}
.r b{{color:{INK};font-weight:600}}.r .n{{color:{BLUE};font-family:Mono;font-size:13.5px}}.r.bad .n{{color:{RED}}}
.sq{{position:absolute;left:0;top:0;width:1280px;height:600px}}
.l{{position:absolute;inset:0;fill:none;stroke:{BLUE};stroke-width:3.4;stroke-linecap:round}}
</style><div class="c"><div class="t"></div>
<svg class="l" viewBox="0 0 1280 600"><path d="M716 156C800 176 862 226 880 306C888 350 904 370 926 384"/><path d="M1094 74C1062 126 1052 190 1050 262"/><path d="M1120 330C1084 342 1050 380 1012 424"/><path d="M971 442L976 520L980 600"/><g fill="{BG}"><circle cx="971" cy="442" r="8"/><circle cx="975" cy="492" r="8"/><circle cx="979" cy="542" r="8"/></g></svg>
{tag(704, 128, 3, "alice", "add mean()")}{tag(1000, 48, 4, "bob", "faster div: tests fail", "bad")}{tag(990, 304, 5, "carol", "write notes")}
<div class="m">{logo()}</div><svg class="sq" viewBox="0 0 1280 600">{squirrel(1056, 420, 156)}</svg><h1>Many agents code<br>at once. The code<br>stays one.</h1>
<p class="s">Version control for many AI agents on one codebase. Merge first, test later: one linear trunk, no branches.</p></div>"""


def panel1(c):
    body = header(c, 1, "Everyone starts at once", "Each agent gets a private folder, at the tip of the trunk.")
    for i, (who, task) in enumerate((("alice", "add mean()"), ("bob", "faster div"), ("carol", "write notes"))):
        x = 36 + i * 316
        body.append(chip(c, x + 148, 118, who))
        body.append(terminal(c, x, 160, 296, [(f'$ jig start "{task}"', "tink"), (f"Carpeta demo-0{i + 1} creada:", "tsoft"),
                                              ("… en la punta del", "tsoft"), ("tronco, @1.", "tsoft")], 15))
        body.append(path(f"M{x + 148} 283C{x + 148} 320 500 310 500 348", c["accent"], 3.4))
    body += [node(c, 500, 362, 1), text(528, 368, "the trunk", 18, c["soft"])]
    return svg(1000, 420, body, c)


def trunk(c, y, kinds, x0=130, step=120, start=1):
    out = [path(f"M{x0 - 66} {y}H{x0 + step * (len(kinds) - 1) + 66}", c["accent"], 3.4)]
    out += [node(c, x0 + i * step, y, start + i, k) for i, k in enumerate(kinds)]
    return out


def panel2(c):
    body = header(c, 2, "They land on one trunk", "Numbered @1, @2, @3. Nothing to branch, nothing to rebase.")
    for who, what, x in (("carol", "notes", 260), ("alice", "mean()", 380), ("bob", "faster div", 500), ("carol", "notes", 620)):
        body += [chip(c, x, 122, who), text(x, 176, what, 17, c["soft"], anchor="middle"),
                 path(f"M{x} 188V242", c["accent"], 3.4)]
    body += trunk(c, 256, ["plain", "plain", "plain", "new", "plain"], x0=140)
    body.append(terminal(c, 140, 308, 720, [('$ jig land "div: use integer division, faster"', "tink"),
                                            ("Entró @4 (1 archivo: 1 modificado).", "tsoft")]))
    body.append(squirrel(748, 132, 150))
    return svg(1000, 420, body, c)


def panel3(c):
    body = header(c, 3, "Tests run after the merge", "On the server, for everything that entered. One change turns them red.")
    body += trunk(c, 190, ["plain", "plain", "green", "red", "plain"], x0=200, step=150)
    body += [mono(500, 147, "@verde", 16, c["green"], 700, "middle"),
             text(650, 147, "breaks div()", 17, c["red"], 700, "middle"),
             text(500, 244, "last tree that passed", 16, c["soft"], anchor="middle")]
    body.append(terminal(c, 100, 254, 800, [("$ jig verify --now --wait", "tink"),
                                            ("La verificación terminó sin dejar la punta en verde", "tred"),
                                            ("$ jig show @4", "tink"),
                                            ('  assert div(7, 2) == 3.5, "div(7, 2) should be 3.5"', "tsoft"),
                                            ("AssertionError: div(7, 2) should be 3.5", "tred")], 16))
    return svg(1000, 420, body, c)


def panel4(c):
    body = header(c, 4, "The culprit is reverted", "jig finds which change broke the tests and reverts only that one. @5 stays.")
    body += trunk(c, 208, ["plain", "plain", "plain", "red", "plain", "revert"], x0=150, step=140)
    body += [path("M850 190C830 126 600 126 572 189", c["red"], 3, "7 8"), path("M568 173L571 192L589 186", c["red"], 3),
             text(711, 128, "@6 undoes @4", 18, c["red"], 700, "middle"),
             text(430, 270, "@verde was here", 16, c["soft"], anchor="middle"),
             mono(850, 270, "@verde", 16, c["green"], 700, "middle"),
             text(640, 270, "next run passes →", 16, c["soft"], anchor="middle")]
    body.append(terminal(c, 100, 310, 800, [("Reversiones recientes:", "tsoft"),
                                            ("  @6 revirtió @4 (bob): AssertionError: div(7, 2) should be 3.5", "tink")], 17))
    return svg(1000, 420, body, c)


def panel5(c):
    body = header(c, 5, "Read why, reapply, fix", "The reason is kept with the line, and the work comes back as a draft.")
    body.append(terminal(c, 40, 108, 920, [
        ("$ jig why calc.py:6", "tink"),
        ("Línea 6 («return a / b») la introdujo @6: «revertido: AssertionError:", "tsoft"),
        ("div(7, 2) should be 3.5 (@4: div: use integer division, faster)»", "tsoft"),
        ("$ jig reapply @4", "tink"),
        ('El cambio @4 ("div: use integer division, faster") quedó como borrador', "tsoft"),
        ('$ jig land "idiv() for integer division" --fixes @4', "tink"),
        ("Entró @7 (1 archivo: 1 modificado).", "tgreen")], 16))
    body += trunk(c, 352, ["red", "plain", "revert", "green"], x0=320, step=120, start=4)
    body.append(text(778, 358, "@7: tests pass", 17, c["green"], 700))
    return svg(1000, 420, body, c)


def shoot(chrome, name, w, h, html, scale, q):
    fonts = "".join(f'@font-face{{font-family:{family};src:url({data(path, "font/woff2")});font-weight:100 900}}'
                    for family, path in ((SERIF, "r3/arbol/libre-caslon-display-400.woff2"),
                                         (SANS, "fuentes/geist.woff2"), (MONO, "fuentes/geist-mono.woff2")))
    page = (f'<meta charset="utf-8"><style>{fonts}*{{box-sizing:border-box;margin:0}}'
            f'html,body{{background:transparent;font-family:Geist}}svg{{display:block}}svg svg{{display:inline}}</style>{html}')
    with tempfile.TemporaryDirectory() as d:
        with open(d + "/p.html", "w", encoding="utf-8") as f:
            f.write(page)
        subprocess.run([chrome, "--headless", "--hide-scrollbars", "--default-background-color=00000000",
                        f"--force-device-scale-factor={scale}", f"--window-size={w},{h}", "--virtual-time-budget=3000",
                        f"--screenshot={d}/p.png", f"file://{d}/p.html"], check=True, capture_output=True, timeout=60)
        out = os.path.join(OUT, name + ".webp")
        subprocess.run(["cwebp", "-quiet", "-q", str(q), "-alpha_q", "100", "-metadata", "none", d + "/p.png", "-o", out],
                       check=True)
    print(name + ".webp", os.path.getsize(out) // 1024, "KB")


def main():
    global ART
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    ART, chrome = os.path.abspath(sys.argv[1]), sys.argv[2]
    shoot(chrome, "cover", 1280, 600, cover(), 1.5, 66)
    for i, panel in enumerate((panel1, panel2, panel3, panel4, panel5), 1):
        shoot(chrome, f"story-{i}", 1000, 420, panel(C), 2, 86)


if __name__ == "__main__":
    main()
