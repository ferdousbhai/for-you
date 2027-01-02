// Urgent ring of crimson-scarlet light round every screen's edges when a new
// `immediate` For you item arrives (courier at the door, meeting starting in
// 10 minutes, live 2FA, emergency).
//
// Lit from the top-right bar where For you lives, with a crisp two-beat
// crimson pulse that reads unmistakably as urgent red and never steals
// keyboard focus. At rest (`visible: root.lit` false), zero frames and zero
// timers run; disabled automatically when Omarchy animations are off.
import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Wayland
import qs.Commons
import qs.Commons as Commons

Item {
  id: root

  readonly property string folder: Quickshell.env("XDG_RUNTIME_DIR") ? Quickshell.env("XDG_RUNTIME_DIR") + "/for-you" : ""
  readonly property int oldAfter: 120
  readonly property int maxStateBytes: 65536

  property bool initialized: false
  property string lastAlertId: ""
  property bool urgentWaiting: false

  property real strength: 0
  property real front: 1
  property real flare: 0
  property real phase: 0
  readonly property bool lit: strength > 0.01 || flare > 0.01

  // Pure crimson-scarlet urgency palette (zero yellow/amber/gold stops).
  readonly property var palette: [
    Commons.Color.urgent,
    Qt.color("#e64553"),
    Qt.color("#c53b53"),
    Qt.color("#ff5f6d")
  ]

  function read(text) {
    var raw = String(text || "")
    var said = {}
    if (raw.length <= root.maxStateBytes) {
      try { said = raw !== "" ? JSON.parse(raw) : {} } catch (e) { said = {} }
    }
    if (!said || typeof said !== "object" || Array.isArray(said)) said = {}
    var fresh = Number(said.at) > 0 && Number(said.at) + root.oldAfter > Date.now() / 1000
    var immCount = fresh ? Math.max(0, Math.floor(Number(said.immediate) || 0)) : 0
    var alertId = fresh && typeof said.immediateAlertId === "string"
      ? said.immediateAlertId.replace(/[\x00-\x1f\x7f]+/g, "").trim().slice(0, 260)
      : ""
    var activeUrgent = fresh && immCount > 0 && alertId !== ""
    if (!root.initialized) {
      root.initialized = true
      root.lastAlertId = alertId
      root.urgentWaiting = activeUrgent
      return
    }
    var isNewAlert = activeUrgent && alertId !== root.lastAlertId
    if (alertId !== "") root.lastAlertId = alertId
    root.urgentWaiting = activeUrgent
    if (isNewAlert && Style.duration(1) > 0) settled.restart()
  }

  FileView {
    id: view
    path: root.folder !== "" ? root.folder + "/state.json" : ""
    watchChanges: root.folder !== ""
    printErrors: false
    onLoaded: root.read(view.text())
    onLoadFailed: root.read("")
    onFileChanged: reload()
  }

  Process {
    running: root.folder !== ""
    command: ["mkdir", "-p", "-m", "700", "--", root.folder]
    onExited: view.reload()
  }

  Timer {
    id: settled
    interval: 120
    onTriggered: if (root.urgentWaiting && Style.duration(1) > 0) glow.restart()
  }

  // Crisp two-beat crimson-scarlet perimeter pulse.
  SequentialAnimation {
    id: glow
    PropertyAction { target: root; properties: "front,flare,strength"; value: 0 }
    ParallelAnimation {
      NumberAnimation { target: root; property: "strength"; to: 0.88; duration: Style.duration(320); easing.type: Easing.OutCubic }
      NumberAnimation { target: root; property: "front"; to: 1; duration: Style.duration(820); easing.type: Easing.OutQuad }
      NumberAnimation { target: root; property: "flare"; to: 1; duration: Style.duration(160); easing.type: Easing.OutQuad }
    }
    ParallelAnimation {
      NumberAnimation { target: root; property: "flare"; to: 0; duration: Style.duration(420); easing.type: Easing.InOutSine }
      NumberAnimation { target: root; property: "strength"; to: 0.45; duration: Style.duration(260); easing.type: Easing.InOutSine }
    }
    ParallelAnimation {
      NumberAnimation { target: root; property: "strength"; to: 0.88; duration: Style.duration(320); easing.type: Easing.OutCubic }
      NumberAnimation { target: root; property: "flare"; to: 0.48; duration: Style.duration(180); easing.type: Easing.OutQuad }
    }
    NumberAnimation { target: root; property: "flare"; to: 0; duration: Style.duration(340); easing.type: Easing.InOutSine }
    PauseAnimation { duration: Style.duration(1500) }
    NumberAnimation { target: root; property: "strength"; to: 0; duration: Style.duration(1200); easing.type: Easing.InOutSine }
  }

  NumberAnimation on phase {
    from: 0; to: 1
    loops: Animation.Infinite
    duration: Math.max(1, Style.duration(3800))
    running: root.lit && Style.duration(1) > 0
  }

  function ringAt(edge, u, width, height) {
    if (edge === "top") return u
    if (edge === "right") return width + u
    if (edge === "bottom") return width + height + (width - u)
    return 2 * width + height + (height - u)
  }
  function mix(a, b, t) {
    return Qt.rgba(a.r + (b.r - a.r) * t, a.g + (b.g - a.g) * t, a.b + (b.b - a.b) * t, 1)
  }
  function paletteAt(t) {
    var scaled = (((t % 1) + 1) % 1) * root.palette.length
    var index = Math.floor(scaled)
    return mix(root.palette[index], root.palette[(index + 1) % root.palette.length], scaled - index)
  }
  function glowAt(s, perimeter, from) {
    var d = Math.abs(s - from) % perimeter
    d = Math.min(d, perimeter - d) / (perimeter / 2)
    var litHere = Math.max(0, Math.min(1, (root.front * 1.12 - d) / 0.12))
    var head = root.flare * Math.exp(-Math.pow((root.front * 1.12 - d) / 0.06, 2))
    // Soft rose-white wave head so the highlight stays crimson rather than warm yellow.
    var colour = mix(paletteAt(s / perimeter * 2 + root.phase), Qt.rgba(1, 0.88, 0.90, 1), Math.min(1, head) * 0.62)
    return Qt.rgba(colour.r, colour.g, colour.b, Math.max(litHere, Math.min(1, head)))
  }

  Variants {
    model: Quickshell.screens

    Scope {
      id: onScreen
      required property var modelData

      Variants {
        model: ["top", "right", "bottom", "left"]

        PanelWindow {
          id: edgeWindow
          required property string modelData
          readonly property string edge: modelData
          readonly property bool horizontal: edge === "top" || edge === "bottom"
          readonly property bool fromStart: edge === "top" || edge === "left"
          readonly property real across: onScreen.modelData.width
          readonly property real down: onScreen.modelData.height
          readonly property real length: horizontal ? across : down
          readonly property real perimeter: 2 * (across + down)
          // Lit from the top bar where For you sits in the right section.
          readonly property real from: across * 0.82
          readonly property real reach: Math.min(1, root.strength + root.flare * 0.5)

          screen: onScreen.modelData
          visible: root.lit
          color: "transparent"
          anchors {
            top: edgeWindow.edge !== "bottom"
            bottom: edgeWindow.edge !== "top"
            left: edgeWindow.edge !== "right"
            right: edgeWindow.edge !== "left"
          }
          implicitWidth: horizontal ? 0 : Style.space(44)
          implicitHeight: horizontal ? Style.space(44) : 0
          exclusionMode: ExclusionMode.Ignore
          mask: Region {}
          WlrLayershell.namespace: "for-you-immediate"
          WlrLayershell.layer: WlrLayer.Overlay
          WlrLayershell.keyboardFocus: WlrKeyboardFocus.None

          readonly property int samples: 16
          readonly property int slices: 12
          property var stops: []
          readonly property var stopPositions: {
            var positions = []
            for (var i = 0; i < edgeWindow.samples; i++) {
              positions.push(root.ringAt(edgeWindow.edge, i / (edgeWindow.samples - 1) * edgeWindow.length, edgeWindow.across, edgeWindow.down))
            }
            return positions
          }

          Component {
            id: stop
            GradientStop {}
          }

          Component.onCompleted: {
            var made = []
            for (var i = 0; i < edgeWindow.samples; i++) made.push(stop.createObject(colours, { position: i / (edgeWindow.samples - 1) }))
            edgeWindow.stops = made
            colours.stops = made
            edgeWindow.paint()
          }

          function paint() {
            if (!edgeWindow.visible || edgeWindow.stops.length === 0 || edgeWindow.perimeter <= 0) return
            var positions = edgeWindow.stopPositions
            for (var i = 0; i < edgeWindow.stops.length; i++) {
              edgeWindow.stops[i].color = root.glowAt(positions[i], edgeWindow.perimeter, edgeWindow.from)
            }
          }

          Connections {
            target: root
            function onPhaseChanged() { edgeWindow.paint() }
          }
          onVisibleChanged: edgeWindow.paint()

          Gradient {
            id: colours
            orientation: edgeWindow.horizontal ? Gradient.Horizontal : Gradient.Vertical
          }

          function dimAt(depth) {
            if (edgeWindow.reach <= 0) return 0
            var x = depth / edgeWindow.reach
            if (x >= 1) return 0
            if (x < 0.3) return 0.85 - (0.85 - 0.38) * (x / 0.3)
            if (x < 0.65) return 0.38 - (0.38 - 0.1) * ((x - 0.3) / 0.35)
            return 0.1 * (1 - (x - 0.65) / 0.35)
          }

          Repeater {
            model: edgeWindow.slices
            Rectangle {
              required property int index
              readonly property real depth: (index + 0.5) / edgeWindow.slices
              readonly property real thick: (edgeWindow.horizontal ? edgeWindow.height : edgeWindow.width) / edgeWindow.slices
              readonly property real along: edgeWindow.fromStart ? index * thick : (edgeWindow.slices - 1 - index) * thick
              x: edgeWindow.horizontal ? 0 : along
              y: edgeWindow.horizontal ? along : 0
              width: edgeWindow.horizontal ? edgeWindow.width : Math.ceil(thick)
              height: edgeWindow.horizontal ? Math.ceil(thick) : edgeWindow.height
              opacity: edgeWindow.dimAt(depth)
              gradient: colours
            }
          }
        }
      }
    }
  }
}
