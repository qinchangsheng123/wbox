# -*- coding: utf-8 -*-
"""默认面板配色表：token 模型 + 明暗两套内置色 + 尺寸。

v2.23.0 起「皮肤」重新定义为「整块面板」：默认皮肤就是 WBOX 自带的那块
控制面板本身，将来换皮肤指整块替换面板实现（布局、控件、交互都可以不同）。
本模块因此不再是皮肤协议，只是**默认面板的取色表**——面板、绘图层、安装器
都从这里取色。`.wbskin` 那套「一套骨架换 26 个 token」的协议假定骨架只有
一份，恰好把可玩性锁死，已随本版删除；第三方面板包的接口不预先设计，等
真要做第一套时按那套面板的实际需求再定。

仍要记住的两条硬约束：

1. tkinter 不认带 alpha 的颜色（`#RRGGBBAA` 会 TclError）。落地前把 8 位色
   按 alpha 合成到「舞台色」上，换成不透明 `#RRGGBB`。合成顺序固定：
   `glass` 先叠到舞台 → 其余 token 再叠到 glass 的结果。
2. 配色全部写死在代码里，不读外部文件：随 exe 走版本，没有包校验这条链路。

`ui_skin` 现在存的是**默认面板内的配色 id**（plain / warm / blue）。老配置
里 liquid-glass / kuan-green 等皮肤 id 走「不存在 → 回落 plain」并写回一次，
界面不会突变白板。将来若引入整块面板替换，面板选择另立键，不复用此值。
"""

# 24 个颜色 token，名字与语义固定。`glass*` 四个沿用旧名，语义是窗口底色与
# 描边，不表示磨砂——改名会让已分发的配置与工具链同时失效，故保持。
DESIGN_ONLY = ('amb0', 'amb1', 'amb2', 'amb3')
STAGE = {'light': '#EDEDF1', 'dark': '#101014'}

METRIC_KEYS = ('row', 'font', 'icon', 'titlebar')
RADIUS_KEYS = ('window', 'card', 'row')

# ---- 内置配色 -------------------------------------------------------------
# 值抄自 design/wbox-skins.html 的 CSS 变量（默认档），另两套只覆盖强调色与
# 表面色，未列出的 token 继承默认——这样三套配色共用一套 metrics 与圆角，
# 「换配色」不碰布局，和「换面板」是两个层级的事。

_PLAIN_LIGHT = {
    'fg': '#000000', 't2': '#595959', 't3': '#767676', 't4': '#A3A3A3',
    'hair': '#E6E6E6', 'hair_strong': '#CFCFCF',
    'fill': '#F0F0F0', 'fill_2': '#F7F7F7', 'press': '#E6E6E6',
    'inset': '#FAFAFA',
    'glass': '#FFFFFF', 'glass_hi': '#FFFFFF',
    'glass_line': '#E6E6E6', 'glass_edge': '#B0B0B0',
    'switch_off': '#C9C9C9', 'knob': '#FFFFFF',
    'on': '#111111', 'on_knob': '#FFFFFF',
    'icon_bg': '#111111', 'icon_fg': '#FFFFFF',
    'amb0': '#FFFFFF', 'amb1': '#F5F5F5', 'amb2': '#E8E8E8', 'amb3': '#FAFAFA',
}
_PLAIN_DARK = {
    'fg': '#F2F2F2', 't2': '#B3B3B3', 't3': '#8C8C8C', 't4': '#5E5E5E',
    'hair': '#242424', 'hair_strong': '#333333',
    'fill': '#1E1E1E', 'fill_2': '#181818', 'press': '#2A2A2A',
    'inset': '#141414',
    'glass': '#111111', 'glass_hi': '#111111',
    'glass_line': '#2A2A2A', 'glass_edge': '#3A3A3A',
    'switch_off': '#3A3A3A', 'knob': '#EDEDED',
    'on': '#EDEDED', 'on_knob': '#111111',
    'icon_bg': '#FFFFFF', 'icon_fg': '#000000',
    'amb0': '#0A0A0A', 'amb1': '#141414', 'amb2': '#000000', 'amb3': '#111111',
}

# 暖灰：褐色强调 + 暖白表面；冷蓝：蓝色强调 + 冷灰表面。
_WARM_LIGHT = {
    't2': '#6B5D50', 't3': '#8A7A6B', 't4': '#AD9E8F',
    'hair': '#E4DCD3', 'hair_strong': '#C9BDB0',
    'fill': '#F2EDE7', 'fill_2': '#F9F6F2', 'press': '#E7DFD6',
    'inset': '#FBF8F4',
    'glass': '#FDFBF8', 'glass_hi': '#FFFFFF',
    'glass_line': '#E4DCD3', 'glass_edge': '#A89B8C',
    'switch_off': '#CFC4B7', 'knob': '#FFFFFF',
    'on': '#7A4E2D', 'on_knob': '#FFFFFF',
    'icon_bg': '#7A4E2D', 'icon_fg': '#FFFFFF',
    'amb0': '#FFF9F2', 'amb1': '#F2E7DA', 'amb2': '#E6D6C5', 'amb3': '#FAF2E9',
}
_WARM_DARK = {
    't2': '#C4B7A9', 't3': '#9E9184', 't4': '#6E6358',
    'hair': '#2A241E', 'hair_strong': '#3B332B',
    'fill': '#221D18', 'fill_2': '#1B1713', 'press': '#2E2720',
    'inset': '#171310',
    'glass': '#191511', 'glass_hi': '#1F1A15',
    'glass_line': '#332A22', 'glass_edge': '#4A3E32',
    'switch_off': '#463A2E', 'knob': '#EFE7DD',
    'on': '#D9A066', 'on_knob': '#1A1410',
    'icon_bg': '#D9A066', 'icon_fg': '#1A1410',
    'amb0': '#120E0A', 'amb1': '#1F1812', 'amb2': '#0B0806', 'amb3': '#17120E',
}
_BLUE_LIGHT = {
    't2': '#4F5F70', 't3': '#6E7E8E', 't4': '#95A3B0',
    'hair': '#DFE6EC', 'hair_strong': '#C4CFD9',
    'fill': '#EDF2F6', 'fill_2': '#F6F9FB', 'press': '#DEE7EF',
    'inset': '#FAFCFD',
    'glass': '#FBFDFF', 'glass_hi': '#FFFFFF',
    'glass_line': '#DFE6EC', 'glass_edge': '#9FADBA',
    'switch_off': '#C5D1DB', 'knob': '#FFFFFF',
    'on': '#1F4E79', 'on_knob': '#FFFFFF',
    'icon_bg': '#1F4E79', 'icon_fg': '#FFFFFF',
    'amb0': '#F4F9FD', 'amb1': '#E4EFF8', 'amb2': '#D2E3F0', 'amb3': '#F0F7FC',
}
_BLUE_DARK = {
    't2': '#B7C4D0', 't3': '#91A0AE', 't4': '#657483',
    'hair': '#202A33', 'hair_strong': '#303D49',
    'fill': '#18212A', 'fill_2': '#131B22', 'press': '#24313C',
    'inset': '#10171D',
    'glass': '#121A21', 'glass_hi': '#18222C',
    'glass_line': '#2B3A46', 'glass_edge': '#40535F',
    'switch_off': '#3B4C59', 'knob': '#E6EEF4',
    'on': '#6FA8DC', 'on_knob': '#101820',
    'icon_bg': '#6FA8DC', 'icon_fg': '#101820',
    'amb0': '#0C1319', 'amb1': '#16222E', 'amb2': '#081017', 'amb3': '#111C25',
}


def _palette(pid, name, light=None, dark=None):
    """一套配色：未覆盖的 token 继承默认档，三套共用同一 metrics/radius。"""
    l = dict(_PLAIN_LIGHT)
    d = dict(_PLAIN_DARK)
    l.update(light or {})
    d.update(dark or {})
    return {
        'id': pid, 'name': name, 'version': '1.0.0',
        'metrics': {'row': 40, 'font': 13, 'icon': 16, 'titlebar': 36},
        'radius': {'window': 0, 'card': 0, 'row': 0},
        'chrome': 'custom',
        'light': l, 'dark': d,
    }


BUILTIN = (
    _palette('plain', '默认'),
    _palette('warm', '暖灰', _WARM_LIGHT, _WARM_DARK),
    _palette('blue', '冷蓝', _BLUE_LIGHT, _BLUE_DARK),
)
DEFAULT_ID = 'plain'
FALLBACK_ID = 'plain'


class SkinError(Exception):
    """颜色不合格，消息可直接展示给用户。"""


# ---- 颜色工具 -------------------------------------------------------------

def _parse(color):
    """'#RRGGBB' / '#RRGGBBAA' -> (r, g, b, a)，a 是 0..1。非法抛 SkinError。"""
    if not isinstance(color, str):
        raise SkinError('颜色必须是字符串：%r' % (color,))
    s = color.strip()
    if not s.startswith('#'):
        raise SkinError('颜色必须以 # 开头：%r' % color)
    body = s[1:]
    if len(body) == 3:                       # #RGB 展开
        body = ''.join(ch * 2 for ch in body)
    if len(body) not in (6, 8):
        raise SkinError('颜色长度必须是 6 或 8 位十六进制：%r' % color)
    try:
        vals = [int(body[i:i + 2], 16) for i in range(0, len(body), 2)]
    except ValueError:
        raise SkinError('颜色含非法十六进制字符：%r' % color)
    if len(vals) == 3:
        vals.append(255)
    return vals[0], vals[1], vals[2], vals[3] / 255.0


def _hex(rgb):
    return '#%02X%02X%02X' % rgb


def _over(fg, bg):
    """fg（可带 alpha）叠到 bg（不透明 rgb 三元组）上，返回不透明 rgb 三元组。"""
    r, g, b, a = _parse(fg)
    if a >= 1.0:
        return (r, g, b)
    return (int(round(r * a + bg[0] * (1 - a))),
            int(round(g * a + bg[1] * (1 - a))),
            int(round(b * a + bg[2] * (1 - a))))


def flatten_tokens(raw, appearance='light'):
    """原始 token（可能带 alpha）-> tkinter 能直接用的不透明色。

    合成顺序不能反：反过来会把 fill（本该浮在窗口底上）算到桌面色上，
    深色主题下所有填充都会偏亮一档。
    """
    stage = _parse(STAGE.get(appearance, STAGE['light']))[:3]
    base = _over(raw['glass'], stage)
    out = {}
    for key, val in raw.items():
        if key in DESIGN_ONLY:
            continue
        if key == 'glass':
            out[key] = _hex(base)
        elif key == 'glass_hi':
            # 顶部高光在 Tk 里没有渐变承载，退化成「比窗口底亮一点」的纯色
            out[key] = _hex(_over(val, base))
        else:
            out[key] = _hex(_over(val, base))
    return out


# ---- 配色对象 -------------------------------------------------------------

class Skin(object):
    """一套配色。`tokens(appearance)` 返回已合成的不透明色。"""

    def __init__(self, data):
        self.id = data['id']
        self.name = data['name']
        self.version = data['version']
        self.chrome = data['chrome']
        self.metrics = dict(data['metrics'])
        self.radius = dict(data['radius'])
        self._light = dict(data['light'])
        self._dark = dict(data.get('dark') or data['light'])
        self._cache = {}

    def tokens(self, appearance='light'):
        key = 'dark' if appearance == 'dark' else 'light'
        if key not in self._cache:
            self._cache[key] = flatten_tokens(
                self._dark if key == 'dark' else self._light, key)
        return dict(self._cache[key])

    @property
    def perf_label(self):
        """兼容旧自检输出：三套配色共用默认面板，成本标签恒为默认骨架。"""
        return '默认骨架'

    def __repr__(self):
        return '<Skin %s v%s>' % (self.id, self.version)


# ---- 取色入口 -------------------------------------------------------------

def builtin_skins():
    return [Skin(d) for d in BUILTIN]


def get(skin_id, base=None, log=None):
    """按 id 找配色；找不到返回 None（调用方决定回退）。

    base / log 只为兼容旧调用签名保留，v2.23.0 起不再扫外部皮肤目录。
    """
    for s in builtin_skins():
        if s.id == skin_id:
            return s
    return None


def resolve(cfg, base=None, log=None):
    """从 config 解出 (配色, appearance)。

    老配置只有 `ui_theme`（light/dark）、没有 `ui_appearance`：明暗直接继承。
    v2.23.0 之前写过皮肤 id（liquid-glass / kuan-green）的配置走「不存在 →
    回落 plain」并留一行日志，界面不突变白板；下次落盘写成实际配色 id。
    """
    cfg = cfg or {}
    appearance = str(cfg.get('ui_appearance') or '').lower()
    if appearance not in ('light', 'dark'):
        legacy = str(cfg.get('ui_theme') or '').lower()
        appearance = legacy if legacy in ('light', 'dark') else 'light'
    sid = cfg.get('ui_skin')
    if not isinstance(sid, str) or not sid:
        sid = DEFAULT_ID
    skin = get(sid)
    if skin is None:
        if log:
            log('配色 %s 不存在，回退 %s' % (sid, FALLBACK_ID))
        skin = get(FALLBACK_ID) or builtin_skins()[0]
    return skin, appearance


def detect_appearance():
    """读系统「应用主题」：0 深色 / 1 浅色。读不到就当浅色。"""
    try:
        import winreg
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER,
                            r'Software\Microsoft\Windows\CurrentVersion\Themes\Personalize') as k:
            val, _ = winreg.QueryValueEx(k, 'AppsUseLightTheme')
        return 'light' if int(val) else 'dark'
    except Exception:
        return 'light'
