"""Drops a list of URIs on a window, as a file manager does (XDND): window id, URIs.

Python's standard library only, through libX11."""

import ctypes
import sys
import time

x = ctypes.CDLL("libX11.so.6")
x.XOpenDisplay.restype = ctypes.c_void_p
D = ctypes.c_void_p
W = ctypes.c_ulong


class ClientMessage(ctypes.Structure):
    _fields_ = [("type", ctypes.c_int), ("serial", W), ("send_event", ctypes.c_int), ("display", D),
                ("window", W), ("message_type", W), ("format", ctypes.c_int), ("data", ctypes.c_long * 5)]


class SelectionRequest(ctypes.Structure):
    _fields_ = [("type", ctypes.c_int), ("serial", W), ("send_event", ctypes.c_int), ("display", D),
                ("owner", W), ("requestor", W), ("selection", W), ("target", W), ("property", W), ("time", W)]


class Selection(ctypes.Structure):
    _fields_ = [("type", ctypes.c_int), ("serial", W), ("send_event", ctypes.c_int), ("display", D),
                ("requestor", W), ("selection", W), ("target", W), ("property", W), ("time", W)]


class Event(ctypes.Union):
    _fields_ = [("type", ctypes.c_int), ("client", ClientMessage), ("request", SelectionRequest),
                ("selection", Selection), ("pad", ctypes.c_long * 24)]


target, uris = int(sys.argv[1]), "\r\n".join(sys.argv[2:]).encode() + b"\r\n"
d = D(x.XOpenDisplay(None))
x.XDefaultRootWindow.restype = W
x.XCreateSimpleWindow.restype = W
x.XInternAtom.restype = W
root = x.XDefaultRootWindow(d)
me = x.XCreateSimpleWindow(d, W(root), 0, 0, 1, 1, 0, W(0), W(0))
atom = lambda name: x.XInternAtom(d, name.encode(), 0)
x.XSetSelectionOwner(d, W(atom("XdndSelection")), W(me), W(0))


def send(name, *data):
    e = Event()
    e.client = ClientMessage(33, 0, 1, d, target, atom(name), 32, (ctypes.c_long * 5)(*data))
    x.XSendEvent(d, W(target), 0, ctypes.c_long(0), ctypes.byref(e))
    x.XFlush(d)


send("XdndEnter", me, 5 << 24, atom("text/uri-list"), 0, 0)
send("XdndPosition", me, 0, 100 << 16 | 100, 0, atom("XdndActionCopy"))
until = time.time() + 5
while time.time() < until:
    if not x.XPending(d):
        time.sleep(0.02)
        continue
    e = Event()
    x.XNextEvent(d, ctypes.byref(e))
    if e.type == 33 and e.client.message_type == atom("XdndStatus"):
        assert e.client.data[1] & 1, "not accepted"
        send("XdndDrop", me, 0, 0, 0, 0)
    elif e.type == 30:
        r = e.request
        x.XChangeProperty(d, W(r.requestor), W(r.property), W(r.target), 8, 0, uris, len(uris))
        answer = Event()
        answer.selection = Selection(31, 0, 1, d, r.requestor, r.selection, r.target, r.property, r.time)
        x.XSendEvent(d, W(r.requestor), 0, ctypes.c_long(0), ctypes.byref(answer))
        x.XFlush(d)
    elif e.type == 33 and e.client.message_type == atom("XdndFinished"):
        sys.exit(0 if e.client.data[1] & 1 else "refused")
sys.exit("no answer")
