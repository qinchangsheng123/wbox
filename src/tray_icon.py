# -*- coding: utf-8 -*-
"""托盘图标（面板侧，v2.9.0）：Shell_NotifyIcon + 独立消息线程。

为什么单独一个线程：托盘回调（左键/右键/气泡）走 Win32 消息循环，不能塞进
Tk 的 after 链——TrackPopupMenu 是阻塞调用，放在主线程会冻住整个面板。
这里自建 message-only 窗口收 Shell 回调，菜单也在本线程弹；给面板的动作
（打开设置 / 退出）只往 queue 里塞命令，由面板主线程轮询取走再碰 Tk。

降级原则与 guard_beat 一致：任何 Win32 失败都按「没有托盘」处理，
绝不抛异常打断面板。托盘是可选装饰，不是功能前提。

v2.14.1「托盘残余」：进程一旦没走到 NIM_DELETE 就消失（被 taskkill / 崩溃），
通知区会留下一枚幽灵图标——鼠标不扫过去它就不消失（实测：新挂一枚图标刷不掉，
WM_SETTINGCHANGE / RedrawWindow / SHChangeNotify 也刷不掉，只有悬停或 explorer
重启才清）。所以摘图标绝不能只交给消息线程的 finally：delete() 是任意线程可调、
幂等、直接走 Shell_NotifyIcon(NIM_DELETE) 的，stop() 与 atexit 都调它。
"""
import atexit
import ctypes
import queue
import threading
import weakref
from ctypes import wintypes

import runtime_mode

NIM_ADD, NIM_MODIFY, NIM_DELETE = 0, 1, 2
NIF_MESSAGE, NIF_ICON, NIF_TIP, NIF_INFO = 1, 2, 4, 0x10
NIIF_INFO = 1
WM_APP = 0x8000
WM_TRAY = WM_APP + 1
WM_BALLOON = WM_APP + 2
WM_CLOSE = 0x0010
WM_NULL = 0x0000
WM_LBUTTONUP = 0x0202
WM_LBUTTONDBLCLK = 0x0203
WM_RBUTTONUP = 0x0205
MF_STRING = 0x0000
TPM_RETURNCMD = 0x0100
TPM_NONOTIFY = 0x0080
IMAGE_ICON = 1
LR_LOADFROMFILE = 0x0010
HWND_MESSAGE = ctypes.c_void_p(-3)

CMD_OPEN, CMD_EXIT = 1, 2

# 进程退出兜底：解释器正常收尾时把还挂着的图标摘掉。被 TerminateProcess /
# os._exit 干掉时不会执行（那种情况谁也救不了，只能靠别再强杀）。
_LIVE = weakref.WeakSet()


def _flush_all():
    for t in list(_LIVE):
        try:
            t.delete()
        except Exception:
            pass


atexit.register(_flush_all)


class NOTIFYICONDATAW(ctypes.Structure):
    _fields_ = [
        ('cbSize', wintypes.DWORD), ('hWnd', wintypes.HWND),
        ('uID', wintypes.UINT), ('uFlags', wintypes.UINT),
        ('uCallbackMessage', wintypes.UINT), ('hIcon', wintypes.HICON),
        ('szTip', wintypes.WCHAR * 128),
        ('dwState', wintypes.DWORD), ('dwStateMask', wintypes.DWORD),
        ('szInfo', wintypes.WCHAR * 256),
        ('uVersion', wintypes.UINT),          # 与 uTimeout 同偏移的 union
        ('szInfoTitle', wintypes.WCHAR * 64), ('dwInfoFlags', wintypes.DWORD),
    ]


class WNDCLASSW(ctypes.Structure):
    _fields_ = [
        ('style', wintypes.UINT), ('lpfnWndProc', ctypes.c_void_p),
        ('cbClsExtra', ctypes.c_int), ('cbWndExtra', ctypes.c_int),
        ('hInstance', wintypes.HINSTANCE), ('hIcon', wintypes.HICON),
        ('hCursor', wintypes.HANDLE), ('hbrBackground', wintypes.HANDLE),
        ('lpszMenuName', wintypes.LPCWSTR), ('lpszClassName', wintypes.LPCWSTR),
    ]


class MSG(ctypes.Structure):
    _fields_ = [
        ('hwnd', wintypes.HWND), ('message', wintypes.UINT),
        ('wParam', wintypes.WPARAM), ('lParam', wintypes.LPARAM),
        ('time', wintypes.DWORD), ('pt_x', wintypes.LONG),
        ('pt_y', wintypes.LONG),
    ]


class POINT(ctypes.Structure):
    _fields_ = [('x', wintypes.LONG), ('y', wintypes.LONG)]


WNDPROC = ctypes.WINFUNCTYPE(ctypes.c_long, wintypes.HWND, wintypes.UINT,
                             wintypes.WPARAM, wintypes.LPARAM)


_USER32 = None


def _build_u():
    u = ctypes.WinDLL('user32', use_last_error=True)
    u.CreateWindowExW.restype = wintypes.HWND
    u.CreateWindowExW.argtypes = [wintypes.DWORD, wintypes.LPCWSTR,
                                  wintypes.LPCWSTR, wintypes.DWORD,
                                  ctypes.c_int, ctypes.c_int, ctypes.c_int,
                                  ctypes.c_int, wintypes.HWND,
                                  wintypes.HMENU, wintypes.HINSTANCE,
                                  wintypes.LPVOID]
    u.DefWindowProcW.restype = ctypes.c_long
    u.DefWindowProcW.argtypes = [wintypes.HWND, wintypes.UINT,
                                 wintypes.WPARAM, wintypes.LPARAM]
    u.LoadImageW.restype = wintypes.HANDLE
    u.LoadImageW.argtypes = [wintypes.HINSTANCE, wintypes.LPCWSTR,
                             wintypes.UINT, ctypes.c_int, ctypes.c_int,
                             wintypes.UINT]
    u.GetMessageW.restype = ctypes.c_int
    u.GetMessageW.argtypes = [ctypes.POINTER(MSG), wintypes.HWND,
                              wintypes.UINT, wintypes.UINT]
    u.TrackPopupMenu.restype = wintypes.BOOL
    u.TrackPopupMenu.argtypes = [wintypes.HMENU, wintypes.UINT, ctypes.c_int,
                                 ctypes.c_int, ctypes.c_int, wintypes.HWND,
                                 wintypes.LPVOID]
    u.CreatePopupMenu.restype = wintypes.HMENU
    u.AppendMenuW.argtypes = [wintypes.HMENU, wintypes.UINT,
                              ctypes.c_size_t, wintypes.LPCWSTR]
    u.DestroyMenu.argtypes = [wintypes.HMENU]
    u.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT,
                               wintypes.WPARAM, wintypes.LPARAM]
    u.SetForegroundWindow.argtypes = [wintypes.HWND]
    u.GetCursorPos.argtypes = [ctypes.POINTER(POINT)]
    u.RegisterClassW.argtypes = [ctypes.POINTER(WNDCLASSW)]
    u.UnregisterClassW.restype = wintypes.BOOL
    u.UnregisterClassW.argtypes = [wintypes.LPCWSTR, wintypes.HINSTANCE]
    u.DestroyWindow.argtypes = [wintypes.HWND]
    u.DestroyIcon.restype = wintypes.BOOL
    u.DestroyIcon.argtypes = [wintypes.HICON]
    # explorer 重启会广播 TaskbarCreated：收到后要自己把图标加回去，
    # 否则图标消失到下次启动面板为止。
    u.RegisterWindowMessageW.restype = wintypes.UINT
    u.RegisterWindowMessageW.argtypes = [wintypes.LPCWSTR]
    # 图标文件读不出来时退回系统默认图标：hIcon=NULL 的 NIM_ADD 在通知区
    # 可能是一块空白，用户会当成"没显示"。
    u.LoadIconW.restype = wintypes.HANDLE
    u.LoadIconW.argtypes = [wintypes.HINSTANCE, ctypes.c_void_p]
    return u


def _u():
    """user32 函数指针表，**进程内只建一次**。

    原来每次调用都重新 WinDLL + 设 25 条 argtypes/restype，而 `_on_msg`
    （窗口过程）每收一条消息就走一次：右键菜单、悬停、TaskbarCreated 全在内。
    持续分配 ctypes 对象会触发 GC，而进程里若有待回收的 tkinter 控件，它的
    `__del__` 会在托盘线程里碰 Tk——那不是线程安全的，实测表现为
    CreateWindowEx 期间卡住、图标挂不上（v2.17.0 复现）。缓存单例既去掉
    每条消息的固定开销，也避开这个跨线程析构坑。
    """
    global _USER32
    if _USER32 is None:
        _USER32 = _build_u()
    return _USER32


_SHELL32 = None


def _build_s():
    s = ctypes.WinDLL('shell32', use_last_error=True)
    s.Shell_NotifyIconW.restype = wintypes.BOOL
    s.Shell_NotifyIconW.argtypes = [wintypes.DWORD,
                                    ctypes.POINTER(NOTIFYICONDATAW)]
    return s


def _s():
    """shell32 同理，只建一次。"""
    global _SHELL32
    if _SHELL32 is None:
        _SHELL32 = _build_s()
    return _SHELL32


class TrayIcon(object):
    """一枚托盘图标 + 右键菜单（打开设置 / 退出）+ 气泡通知。

    commands 是线程安全队列：面板主线程轮询取 (CMD_OPEN|CMD_EXIT,)。
    active 为 False 表示任何一环没起来，调用方应当作「没有托盘」继续跑。
    """

    def __init__(self, icon_path, tip='WBOX', title=None):
        self.icon_path = icon_path
        self.tip = tip
        # 消息窗标题必须按模式隔离：重复启动时 win_env 按标题找已有托盘，
        # 两种模式同名会把对方的面板唤到前台。
        self.title = title or runtime_mode.tray_window_title()
        self.commands = queue.Queue()
        self.active = False
        self.error = ''           # 起不来的原因，面板写日志用（不弹框）
        self._balloons = queue.Queue()
        self._hwnd = None
        self._thread = None
        self._ready = threading.Event()
        self._wndproc = None      # 保持引用，防回调被 GC
        self._taskbar_msg = 0     # explorer 重启广播（TaskbarCreated）
        self._nid = None          # 已注册的 NOTIFYICONDATAW
        self._deleted = False     # 图标是否已摘（delete() 幂等标记）
        _LIVE.add(self)

    # ---- 主线程 API ----
    def start(self):
        """返回本次是否成功。失败后**允许重试**：开机自启时 explorer 还没
        准备好托盘，Shell_NotifyIcon 会失败；旧实现把 _thread 留着，第二次
        start() 直接返回 False，整个会话就再也没有图标。"""
        if self.active:
            return True
        t = self._thread
        if t is not None and t.is_alive():
            self._ready.wait(1.0)
            return self.active
        self._ready.clear()
        self._thread = threading.Thread(target=self._run, name='wbox-tray',
                                        daemon=True)
        self._thread.start()
        self._ready.wait(3.0)
        if not self.active:
            self._thread = None   # 线程已结束，下次重建类/窗口
        return self.active

    def balloon(self, title, text):
        if not self.active or self._hwnd is None:
            return
        self._balloons.put((title, text))
        try:
            _u().PostMessageW(self._hwnd, WM_BALLOON, 0, 0)
        except Exception:
            pass

    def set_icon(self, icon_path):
        """主题切换时换托盘 glyph（NIM_MODIFY）。Shell_NotifyIconW 任意线程可调。"""
        if not self.active or self._hwnd is None or icon_path == self.icon_path:
            return
        u = _u()
        hicon = u.LoadImageW(None, icon_path, IMAGE_ICON, 16, 16,
                             LR_LOADFROMFILE)
        if not hicon:
            return
        old = self._nid.hIcon
        self.icon_path = icon_path
        nid = self._nid
        nid.uFlags = NIF_ICON
        nid.hIcon = hicon
        try:
            _s().Shell_NotifyIconW(NIM_MODIFY, ctypes.byref(nid))
        finally:
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP
        if old:
            try:
                u.DestroyIcon(old)
            except Exception:
                pass

    def delete(self):
        """摘掉通知区图标：任意线程可调、可重复调用，返回本次是否真发了命令。

        Shell_NotifyIcon 明确支持跨线程调用，所以这里不排队、不等消息线程。
        只靠线程自己的 finally 摘是不够的：stop() 里 join 超时、进程被
        TerminateProcess 杀掉，都会让 finally 根本没机会跑，通知区就留一枚
        幽灵图标（鼠标扫过才消失）。
        """
        nid = self._nid
        if nid is None or self._deleted:
            return False
        self._deleted = True
        self.active = False
        try:
            _s().Shell_NotifyIconW(NIM_DELETE, ctypes.byref(nid))
            return True
        except Exception:
            return False

    def stop(self, timeout=1.0):
        """退出：先请消息线程收工，但**摘图标不等它**。

        timeout 只决定等线程多久；超时也照样当场 delete()——线程可能正卡在
        TrackPopupMenu 里，等它是没有意义的。
        """
        hwnd = self._hwnd
        if hwnd is not None:
            try:
                _u().PostMessageW(hwnd, WM_CLOSE, 0, 0)
            except Exception:
                pass
        t = self._thread
        if t is not None:
            t.join(timeout=timeout)
            if not t.is_alive():
                self._thread = None
        self.delete()
        self.active = False

    # ---- 消息线程 ----
    def _run(self):
        try:
            self._loop()
        except Exception as e:
            self.active = False
            self.error = '托盘线程异常：%r' % (e,)
        finally:
            self._ready.set()

    def _loop(self):
        u, s = _u(), _s()
        k = ctypes.WinDLL('kernel32', use_last_error=True)
        k.GetModuleHandleW.restype = wintypes.HMODULE
        k.GetModuleHandleW.argtypes = [wintypes.LPCWSTR]
        hinst = k.GetModuleHandleW(None)
        # 类名进程全局：同名类第二次 RegisterClassW 必失败（同进程再建托盘
        # 会静默死掉），按实例 + 第几次尝试区分并在销窗后注销。带尝试序号是
        # 因为 stop() 超时后旧线程可能还活着（卡在右键菜单），此时重建托盘
        # 若沿用同名类会一直失败，表现成「托盘再也起不来」。
        self._gen = getattr(self, '_gen', 0) + 1
        cls_name = 'WBOXTrayMsg_%x_%d' % (id(self), self._gen)

        self._wndproc = WNDPROC(self._on_msg)
        wc = WNDCLASSW()
        wc.lpfnWndProc = ctypes.cast(self._wndproc, ctypes.c_void_p)
        wc.hInstance = hinst
        wc.lpszClassName = cls_name
        if not u.RegisterClassW(ctypes.byref(wc)):
            self.error = 'RegisterClassW 失败（类名冲突）'
            return
        hwnd = u.CreateWindowExW(0, cls_name, self.title, 0, 0, 0, 0, 0,
                                 HWND_MESSAGE, None, hinst, None)
        if not hwnd:
            u.UnregisterClassW(cls_name, hinst)
            self.error = 'CreateWindowExW 失败'
            return
        self._hwnd = hwnd
        self._taskbar_msg = u.RegisterWindowMessageW('TaskbarCreated')
        hicon = u.LoadImageW(None, self.icon_path, IMAGE_ICON, 16, 16,
                             LR_LOADFROMFILE)
        if not hicon:
            # IDI_APPLICATION = 32512，走 MAKEINTRESOURCE
            hicon = u.LoadIconW(None, ctypes.c_void_p(32512))
        nid = NOTIFYICONDATAW()
        nid.cbSize = ctypes.sizeof(nid)
        nid.hWnd = hwnd
        nid.uID = 1
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP
        nid.uCallbackMessage = WM_TRAY
        nid.hIcon = hicon
        nid.szTip = self.tip[:127]
        if not s.Shell_NotifyIconW(NIM_ADD, ctypes.byref(nid)):
            u.DestroyWindow(hwnd)
            u.UnregisterClassW(cls_name, hinst)
            self._hwnd = None
            self.error = 'Shell_NotifyIcon(NIM_ADD) 失败（explorer 可能未就绪）'
            return
        self._nid = nid
        self._deleted = False     # 重新挂上了，允许再摘
        self.active = True
        self._ready.set()
        try:
            msg = MSG()
            while u.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
                u.TranslateMessage(ctypes.byref(msg))
                u.DispatchMessageW(ctypes.byref(msg))
        finally:
            # 正常退出（WM_CLOSE -> PostQuitMessage）或消息循环抛异常都必须
            # 摘图标：否则通知区留一枚幽灵图标，面板自愈重建时又挂一枚新的，
            # 看起来就是「托盘多个 W」。走 delete() 而不是内联调用，是为了和
            # stop()/atexit 共用同一套幂等标记，不重复摘、也不会漏摘。
            # 只在「当前挂的还是自己这枚」时走 delete()：同一实例被重新
            # start 过时，旧线程不该把新图标摘掉。
            if self._nid is nid:
                self.delete()
            else:
                try:
                    s.Shell_NotifyIconW(NIM_DELETE, ctypes.byref(nid))
                except Exception:
                    pass
            u.DestroyWindow(hwnd)
            u.UnregisterClassW(cls_name, hinst)
            self._hwnd = None
            self.active = False

    def _on_msg(self, hwnd, msg, wp, lp):
        u = _u()
        if msg and msg == self._taskbar_msg:
            self._readd()
            return 0
        if msg == WM_TRAY:
            ev = lp & 0xFFFF
            if ev in (WM_LBUTTONUP, WM_LBUTTONDBLCLK):
                self.commands.put((CMD_OPEN,))
            elif ev == WM_RBUTTONUP:
                self._menu(hwnd)
            return 0
        if msg == WM_BALLOON:
            self._show_balloon()
            return 0
        if msg == WM_CLOSE:
            u.PostQuitMessage(0)
            return 0
        return u.DefWindowProcW(hwnd, msg, wp, lp)

    def _readd(self):
        """explorer 重启后通知区被清空：收到 TaskbarCreated 就重挂一次。
        NIM_ADD 对同一 (hWnd,uID) 是幂等的，重复调用不会出现两枚图标。"""
        nid = getattr(self, '_nid', None)
        if nid is None:
            return
        try:
            _s().Shell_NotifyIconW(NIM_ADD, ctypes.byref(nid))
        except Exception:
            pass

    def _menu(self, hwnd):
        u = _u()
        try:
            hmenu = u.CreatePopupMenu()
            u.AppendMenuW(hmenu, MF_STRING, CMD_OPEN, '打开设置')
            u.AppendMenuW(hmenu, MF_STRING, CMD_EXIT, '退出')
            pt = POINT()
            u.GetCursorPos(ctypes.byref(pt))
            # 标准坑：不 SetForegroundWindow，菜单点外面不收、焦点不回 tray
            u.SetForegroundWindow(hwnd)
            cmd = u.TrackPopupMenu(hmenu, TPM_RETURNCMD | TPM_NONOTIFY,
                                   pt.x, pt.y, 0, hwnd, None)
            u.PostMessageW(hwnd, WM_NULL, 0, 0)
            u.DestroyMenu(hmenu)
            if cmd:
                self.commands.put((int(cmd),))
        except Exception:
            pass

    def _show_balloon(self):
        try:
            title, text = self._balloons.get_nowait()
        except queue.Empty:
            return
        try:
            nid = self._nid
            nid.uFlags = NIF_INFO
            nid.szInfo = text[:255]
            nid.szInfoTitle = title[:63]
            nid.dwInfoFlags = NIIF_INFO
            nid.uVersion = 5000
            _s().Shell_NotifyIconW(NIM_MODIFY, ctypes.byref(nid))
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP
        except Exception:
            pass