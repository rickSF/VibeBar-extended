"""A private StatusNotifierWatcher for ci-linux-smoke.sh."""
import sys

import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

WATCHER = "org.kde.StatusNotifierWatcher"
PROPERTIES = "org.freedesktop.DBus.Properties"


class Panel(dbus.service.Object):
    host = True
    item = None

    @dbus.service.method(WATCHER, in_signature="s", out_signature="")
    def RegisterStatusNotifierItem(self, address):
        if sys.argv[1] == "reject":
            print("rejected", flush=True)
            raise dbus.exceptions.DBusException("Registration refused")
        self.item = str(address)
        print(self.item, flush=True)
        self.StatusNotifierItemRegistered(self.item)

    @dbus.service.method(PROPERTIES, in_signature="ss", out_signature="v")
    def Get(self, iface, key):
        assert iface == WATCHER
        if key == "IsStatusNotifierHostRegistered":
            return dbus.Boolean(self.host)
        assert key == "RegisteredStatusNotifierItems"
        if sys.argv[1] == "reject":
            print("items-checked", flush=True)
        # Keep a foreign item registered even when VibeBar's request fails.
        items = [bus.get_unique_name() + "/StatusNotifierItem"]
        if self.item:
            items.append(self.item + "/StatusNotifierItem")
        return dbus.Array(items, signature="s")

    @dbus.service.signal(WATCHER, signature="s")
    def StatusNotifierItemRegistered(self, address):
        pass

    @dbus.service.signal(WATCHER, signature="")
    def StatusNotifierHostRegistered(self):
        pass

    @dbus.service.signal(PROPERTIES, signature="sa{sv}as")
    def PropertiesChanged(self, iface, values, invalidated):
        pass

    @dbus.service.method("org.vibebar.Test", in_signature="b", out_signature="")
    def SetHost(self, available):
        self.host = bool(available)
        # Exercise the two independent notification paths.
        if self.host:
            self.StatusNotifierHostRegistered()
        else:
            self.PropertiesChanged(
                WATCHER, {"IsStatusNotifierHostRegistered": dbus.Boolean(False)}, []
            )


DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
panel = Panel(bus, "/StatusNotifierWatcher")
name = dbus.service.BusName(WATCHER, bus)
GLib.MainLoop().run()
