// A minimal Quickshell config for the harness's own test of SessionBuilder::quickshell_config
// (e2e/tests/headless.rs): one bar at the bottom of every output in a colour a readback can
// find, and the `debug.state` IPC call the port's tests read (QS-1). The port's tests run the
// real port; this only proves that the harness copies a config, starts qs and talks to it.
import Quickshell
import Quickshell.Io
import Quickshell.Wayland
import QtQuick

ShellRoot {
    Variants {
        model: Quickshell.screens

        PanelWindow {
            required property var modelData
            screen: modelData
            WlrLayershell.namespace: "skarn-e2e-fixture"
            anchors {
                bottom: true
                left: true
                right: true
            }
            implicitHeight: 30
            exclusiveZone: 30
            color: "#204080"
        }
    }

    IpcHandler {
        target: "debug"

        function state(): string {
            return JSON.stringify({ ipcReady: true, fixture: true, screens: Quickshell.screens.length });
        }
    }
}
