// Card content for the ferdousbhai.for-you bar widget:
// - Feed view (hover or left click): curated items with Open, Ask, Snooze 24h, Archive, Done,
//   Dismiss, Refresh, Handle all (when an agent command is configured/detected), and collapsible Handled Undo drawer.
// - Settings view (right click): decision model switcher, waiting raw events, and Restart daemon.
//
// Every text node is Plain (`Text.PlainText`) so untrusted email/chat subjects never render markup.
pragma ComponentBehavior: Bound
import QtQuick
import qs.Commons
import qs.Commons as Commons
import qs.Ui

Column {
  id: card

  required property var widget
  required property var words

  readonly property color ink: Commons.Color.popups.text
  readonly property real faint: 0.6
  readonly property bool settings: card.widget.settingsOpen === true
  readonly property var listedDecisions: widget.decisionModelsOf(widget.decisionShowing)
  property bool pickingDecision: false

  onPickingDecisionChanged: {
    if (pickingDecision) card.widget.loadDecisionModels()
  }
  Connections {
    target: card.widget
    function onPopupOpenChanged() {
      if (!card.widget.popupOpen) card.pickingDecision = false
    }
  }

  readonly property int rows: 7
  readonly property real rowHeight: Style.font.bodySmall + Style.space(10)
  function listHeight(count, spacing) {
    return Math.min(count, card.rows) * (card.rowHeight + spacing) - (count > 0 ? spacing : 0)
  }

  spacing: Style.space(6)

  function actionLabel(name) {
    if (name === "archive") return card.words.t("action.archive")
    if (name === "spam") return card.words.t("action.spam")
    if (name === "trash") return card.words.t("action.trash")
    if (name === "block") return card.words.t("action.block")
    if (name === "done") return card.words.t("action.done")
    return ""
  }

  function formatArgs(template, args) {
    return String(template).replace(/%([1-9])/g, function(match, n) {
      var idx = Number(n) - 1
      return idx >= 0 && idx < args.length ? String(args[idx]) : match
    })
  }

  component Plain: Text {
    textFormat: Text.PlainText
    color: card.ink
    font.family: Style.font.family
    font.pixelSize: Style.font.body
    elide: Text.ElideRight
    maximumLineCount: 1
  }

  component PillButton: Rectangle {
    id: pill
    required property string text
    property bool active: false
    property bool strong: false
    signal clicked()

    implicitWidth: pillLabel.implicitWidth + Style.space(12)
    implicitHeight: pillLabel.implicitHeight + Style.space(6)
    radius: Style.cornerRadius
    color: pillMouse.containsMouse ? Style.hoverFill : "transparent"
    border.width: 1
    border.color: Qt.alpha(card.ink, pill.active || pillMouse.containsMouse ? 0.6 : 0.25)

    Plain {
      id: pillLabel
      anchors.centerIn: parent
      text: pill.text
      font.pixelSize: Style.font.caption
      font.bold: pill.strong
      opacity: pill.active || pillMouse.containsMouse ? 1 : 0.85
    }
    MouseArea {
      id: pillMouse
      anchors.fill: parent
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: pill.clicked()
    }
  }

  component IconTile: Rectangle {
    id: tile
    required property string glyph
    property string tooltip: ""
    signal clicked()

    width: Style.space(26)
    height: width
    radius: Math.max(Style.cornerRadius, Style.space(6))
    color: Qt.alpha(card.ink, tileMouse.containsMouse ? 0.22 : 0.12)
    Accessible.role: Accessible.Button
    Accessible.name: tile.tooltip

    Plain {
      anchors.centerIn: parent
      text: tile.glyph
      font.pixelSize: Style.font.body
      opacity: tileMouse.containsMouse ? 1 : 0.8
    }
    PanelToolTip {
      visible: tileMouse.containsMouse && tile.tooltip !== ""
      text: tile.tooltip
    }
    MouseArea {
      id: tileMouse
      anchors.fill: parent
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: tile.clicked()
    }
  }

  component ForYouRow: Item {
    id: fyRow
    required property var item
    property int rowIndex: 0
    readonly property var entry: item && typeof item === "object" ? item : ({})
    readonly property string metaText: {
      var parts = []
      if (entry.source) parts.push(entry.source)
      if (entry.from) parts.push(entry.from)
      if (entry.due) parts.push(entry.due)
      return parts.join(" · ")
    }

    width: card.width
    height: fyBody.implicitHeight + Style.space(8)

    HoverHandler { id: fyHover }

    Rectangle {
      visible: fyRow.rowIndex > 0
      anchors.top: parent.top
      anchors.left: parent.left
      anchors.right: parent.right
      height: 1
      color: Qt.alpha(card.ink, 0.08)
    }
    Rectangle {
      anchors.fill: parent
      radius: Style.cornerRadius
      color: fyHover.hovered ? Style.hoverFill : "transparent"
    }
    Rectangle {
      visible: fyRow.entry.immediate === true
      anchors.left: parent.left
      anchors.top: parent.top
      anchors.bottom: parent.bottom
      anchors.topMargin: Style.space(4)
      anchors.bottomMargin: Style.space(4)
      width: 2
      radius: 1
      color: Commons.Color.urgent
    }
    Column {
      id: fyBody
      anchors.left: parent.left
      anchors.leftMargin: fyRow.entry.immediate === true ? Style.space(9) : Style.space(4)
      anchors.right: fyActions.width > 0 ? fyActions.left : parent.right
      anchors.rightMargin: fyActions.width > 0 ? Style.space(8) : Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      spacing: Style.space(1)

      Item {
        width: parent.width
        height: Math.max(fyTitleText.implicitHeight, nowBadge.visible ? nowBadge.height : 0)

        Rectangle {
          id: nowBadge
          visible: fyRow.entry.immediate === true
          anchors.left: parent.left
          anchors.verticalCenter: parent.verticalCenter
          width: nowLabel.implicitWidth + Style.space(8)
          height: nowLabel.implicitHeight + Style.space(2)
          radius: Math.max(Style.cornerRadius, Style.space(4))
          color: Qt.alpha(Commons.Color.urgent, nowMouse.containsMouse ? 0.28 : 0.16)
          border.width: 1
          border.color: Qt.alpha(Commons.Color.urgent, nowMouse.containsMouse ? 0.85 : 0.55)
          Accessible.role: Accessible.Button
          Accessible.name: card.words.t("action.notUrgent")

          Plain {
            id: nowLabel
            anchors.centerIn: parent
            text: card.words.t("card.for-you.now")
            color: Commons.Color.urgent
            font.pixelSize: Style.font.caption
            font.bold: true
          }
          PanelToolTip {
            visible: nowMouse.containsMouse
            text: card.words.t("action.notUrgent")
          }
          MouseArea {
            id: nowMouse
            anchors.fill: parent
            z: 2
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: if (fyRow.entry.id) card.widget.notUrgentForYou(fyRow.entry.id)
          }
        }
        Plain {
          id: fyTitleText
          anchors.left: nowBadge.visible ? nowBadge.right : parent.left
          anchors.leftMargin: nowBadge.visible ? Style.space(6) : 0
          anchors.right: parent.right
          anchors.verticalCenter: parent.verticalCenter
          text: fyRow.entry.title || ""
          font.pixelSize: Style.font.bodySmall
          opacity: 0.95
        }
      }
      Plain {
        visible: fyRow.metaText !== ""
        width: parent.width
        text: fyRow.metaText
        font.pixelSize: Style.font.caption
        opacity: card.faint
      }
    }
    MouseArea {
      id: fyBodyMouse
      anchors.left: parent.left
      anchors.leftMargin: nowBadge.visible ? (nowBadge.width + Style.space(12)) : 0
      anchors.right: fyActions.width > 0 ? fyActions.left : parent.right
      anchors.top: parent.top
      anchors.bottom: parent.bottom
      acceptedButtons: Qt.LeftButton
      cursorShape: (fyRow.entry.canOpen || card.widget.agentCommand.length > 0) ? Qt.PointingHandCursor : Qt.ArrowCursor
      onClicked: {
        if (!fyRow.entry.id) return
        if (fyRow.entry.canOpen) card.widget.openForYou(fyRow.entry.id)
        else if (card.widget.agentCommand.length > 0) card.widget.prefillForYou(fyRow.entry.id)
      }
    }
    Row {
      id: fyActions
      anchors.right: parent.right
      anchors.rightMargin: Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      spacing: Style.space(4)

      IconTile {
        visible: fyHover.hovered && card.widget.agentCommand.length > 0
        anchors.verticalCenter: parent.verticalCenter
        glyph: "󰍪"
        tooltip: card.words.t("card.for-you.ask")
        onClicked: if (fyRow.entry.id) card.widget.prefillForYou(fyRow.entry.id)
      }
      IconTile {
        visible: fyHover.hovered
        anchors.verticalCenter: parent.verticalCenter
        glyph: "󰒲"
        tooltip: card.words.t("card.for-you.snooze")
        onClicked: if (fyRow.entry.id) card.widget.snoozeForYou(fyRow.entry.id)
      }
      IconTile {
        visible: fyHover.hovered && fyRow.entry.canArchive === true
        anchors.verticalCenter: parent.verticalCenter
        glyph: "󱉚"
        tooltip: card.words.t("action.archive")
        onClicked: if (fyRow.entry.id) card.widget.archiveForYou(fyRow.entry.id)
      }
      IconTile {
        visible: fyHover.hovered
        anchors.verticalCenter: parent.verticalCenter
        glyph: "󰄬"
        tooltip: card.words.t("action.done")
        onClicked: if (fyRow.entry.id) card.widget.doneForYou(fyRow.entry.id)
      }
      IconTile {
        visible: fyHover.hovered
        anchors.verticalCenter: parent.verticalCenter
        glyph: "✕"
        tooltip: card.words.t("action.dismiss")
        onClicked: if (fyRow.entry.id) card.widget.dismissForYou(fyRow.entry.id)
      }
    }
  }

  component CompactRow: Rectangle {
    id: metaRow
    required property string label
    required property string value
    property string glyph: ""
    property bool interactive: true
    property bool active: false
    property bool dimValue: false
    signal activated()

    width: parent ? parent.width : card.width
    height: Math.max(metaLabel.implicitHeight, metaValue.implicitHeight) + Style.space(8)
    radius: Style.cornerRadius
    color: (metaRow.interactive && metaMouse.containsMouse) || metaRow.active ? Style.hoverFill : "transparent"

    Plain {
      id: metaLabel
      anchors.left: parent.left
      anchors.leftMargin: Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      text: metaRow.label
      font.pixelSize: Style.font.bodySmall
      opacity: card.faint
    }
    Plain {
      id: metaValue
      anchors.left: metaLabel.right
      anchors.leftMargin: Style.space(12)
      anchors.right: metaGlyph.visible ? metaGlyph.left : parent.right
      anchors.rightMargin: metaGlyph.visible ? Style.space(6) : Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      horizontalAlignment: LayoutMirroring.enabled ? Text.AlignLeft : Text.AlignRight
      text: metaRow.value
      font.pixelSize: Style.font.bodySmall
      opacity: metaRow.dimValue ? card.faint : 1
    }
    Plain {
      id: metaGlyph
      visible: metaRow.glyph !== ""
      width: Math.max(implicitWidth, Style.font.bodySmall)
      horizontalAlignment: Text.AlignHCenter
      anchors.right: parent.right
      anchors.rightMargin: Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      text: metaRow.glyph
      font.pixelSize: Style.font.bodySmall
      opacity: (metaRow.interactive && metaMouse.containsMouse) || metaRow.active ? 1 : card.faint
    }
    MouseArea {
      id: metaMouse
      anchors.fill: parent
      enabled: metaRow.interactive
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: metaRow.activated()
    }
  }

  Plain {
    visible: card.widget.failing !== ""
    width: parent.width
    leftPadding: Style.space(4)
    text: card.words.t("card.failing").arg(card.widget.failing)
    font.pixelSize: Style.font.bodySmall
  }

  // Settings hero (shown on right click or when for-youd is away).
  PanelHero {
    visible: card.settings || !card.widget.fresh
    width: parent.width
    title: card.words.t("card.title")
    meta: !card.widget.fresh
      ? card.words.t("card.away")
      : card.widget.forYouCount > 0
        ? card.words.tn("state.waiting", card.widget.forYouCount).arg(Commons.I18n.formatNumber(card.widget.forYouCount))
        : card.words.t("state.empty")
    foreground: card.ink
    iconOpacity: card.widget.fresh ? 1 : 0.5
    iconComponent: Component {
      Plain {
        text: card.widget.forYouWaiting ? "󱉲" : "󰚇"
        font.pixelSize: Style.font.display
        color: card.ink
      }
    }
  }

  // Curated For you feed view (hover or left click when for-youd is running).
  Column {
    visible: !card.settings && card.widget.fresh
    width: parent.width
    spacing: Style.space(4)

    Item {
      width: parent.width
      height: Math.max(forYouTitle.implicitHeight, forYouHeaderRight.implicitHeight)

      PanelSectionHeader {
        id: forYouTitle
        anchors.left: parent.left
        anchors.verticalCenter: parent.verticalCenter
        width: parent.width - forYouHeaderRight.width - Style.space(8)
        text: card.widget.forYouCount > 0
          ? card.words.tn("state.waiting", card.widget.forYouCount).arg(Commons.I18n.formatNumber(card.widget.forYouCount))
          : card.words.t("card.title")
        foreground: card.ink
        elide: Text.ElideRight
      }
      Row {
        id: forYouHeaderRight
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        spacing: Style.space(8)

        PillButton {
          visible: card.widget.forYouCount > 0 && card.widget.handleAllCommand.length > 0
          anchors.verticalCenter: parent.verticalCenter
          opacity: card.widget.forYouHandling ? card.faint : 1
          text: card.widget.forYouHandling ? card.words.t("card.for-you.handling") : card.words.t("card.for-you.handleAll")
          onClicked: card.widget.handleAllForYou()
        }
        Plain {
          id: forYouRefresh
          anchors.verticalCenter: parent.verticalCenter
          text: card.widget.forYouRefreshing ? "…" : card.words.t("card.for-you.refresh")
          font.pixelSize: Style.font.caption
          opacity: forYouRefreshMouse.containsMouse ? 1 : card.faint
          MouseArea {
            id: forYouRefreshMouse
            anchors.fill: parent
            anchors.margins: -Style.space(4)
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: card.widget.refreshForYou()
          }
        }
      }
    }
    Plain {
      visible: card.widget.forYouError !== ""
      width: parent.width
      leftPadding: Style.space(4)
      text: card.widget.forYouError
      color: Commons.Color.urgent
      font.pixelSize: Style.font.caption
      wrapMode: Text.WordWrap
      maximumLineCount: 2
    }
    Plain {
      visible: card.widget.forYouItems.length === 0 && card.widget.forYouCount === 0
      width: parent.width
      leftPadding: Style.space(4)
      text: card.words.t("state.empty")
      font.pixelSize: Style.font.bodySmall
      opacity: card.faint
    }
    Column {
      visible: card.widget.forYouItems.length > 0
      width: parent.width
      spacing: 0

      Repeater {
        model: card.widget.forYouItems
        delegate: ForYouRow {
          required property var modelData
          required property int index
          item: modelData
          rowIndex: index
        }
      }
    }
    Plain {
      visible: card.widget.forYouMore > 0
      width: parent.width
      leftPadding: Style.space(4)
      text: card.words.tn("card.for-you.more", card.widget.forYouMore).arg(card.widget.forYouMore)
      font.pixelSize: Style.font.caption
      opacity: card.faint
    }
    Column {
      visible: card.widget.forYouWaits.length > 0
      width: parent.width
      spacing: Style.space(2)

      Rectangle {
        width: parent.width
        height: waitsHeader.implicitHeight + Style.space(6)
        radius: Style.cornerRadius
        color: waitsMouse.containsMouse ? Style.hoverFill : "transparent"

        Plain {
          id: waitsHeader
          readonly property int totalWaits: Math.max(card.widget.waitsCount, card.widget.forYouWaits.length)
          anchors.left: parent.left
          anchors.leftMargin: Style.space(4)
          anchors.right: waitsArrow.left
          anchors.rightMargin: Style.space(6)
          anchors.verticalCenter: parent.verticalCenter
          text: card.words.tn("card.for-you.waits", totalWaits).arg(Commons.I18n.formatNumber(totalWaits))
          font.pixelSize: Style.font.bodySmall
          opacity: card.faint
        }
        Plain {
          id: waitsArrow
          width: Math.max(implicitWidth, Style.font.bodySmall)
          horizontalAlignment: Text.AlignHCenter
          anchors.right: parent.right
          anchors.rightMargin: Style.space(4)
          anchors.verticalCenter: parent.verticalCenter
          text: card.widget.forYouWaitsOpen ? "▴" : "▾"
          font.pixelSize: Style.font.bodySmall
          opacity: card.faint
        }
        MouseArea {
          id: waitsMouse
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: card.widget.forYouWaitsOpen = !card.widget.forYouWaitsOpen
        }
      }
      Repeater {
        model: card.widget.forYouWaitsOpen ? card.widget.forYouWaits : []

        delegate: Item {
          id: waitRow
          required property var modelData
          readonly property string metaText: {
            var parts = [waitRow.modelData.id]
            if (waitRow.modelData.status === "running") parts.push(card.words.t("card.for-you.waitRunning"))
            if (waitRow.modelData.sources !== "") parts.push(waitRow.modelData.sources)
            if (waitRow.modelData.expires !== "") parts.push(waitRow.modelData.expires)
            return parts.join(" · ")
          }
          width: card.width
          height: waitTextCol.implicitHeight + Style.space(6)

          Column {
            id: waitTextCol
            anchors.left: parent.left
            anchors.leftMargin: Style.space(4)
            anchors.right: cancelWaitBtn.left
            anchors.rightMargin: Style.space(8)
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(1)

            Plain {
              width: parent.width
              text: waitRow.modelData.when
              font.pixelSize: Style.font.bodySmall
              opacity: 0.9
            }
            Plain {
              width: parent.width
              text: waitRow.metaText
              font.pixelSize: Style.font.caption
              opacity: card.faint
            }
          }
          Plain {
            id: cancelWaitBtn
            anchors.right: parent.right
            anchors.rightMargin: Style.space(4)
            anchors.verticalCenter: parent.verticalCenter
            text: card.words.t("card.for-you.cancel")
            font.pixelSize: Style.font.caption
            opacity: cancelWaitMouse.containsMouse ? 1 : card.faint
            MouseArea {
              id: cancelWaitMouse
              anchors.fill: parent
              anchors.margins: -Style.space(4)
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: card.widget.cancelWait(waitRow.modelData.id)
            }
          }
        }
      }
    }
    Column {
      visible: card.widget.forYouActions.length > 0
      width: parent.width
      spacing: Style.space(2)

      Rectangle {
        width: parent.width
        height: handledHeader.implicitHeight + Style.space(6)
        radius: Style.cornerRadius
        color: handledMouse.containsMouse ? Style.hoverFill : "transparent"

        Plain {
          id: handledHeader
          anchors.left: parent.left
          anchors.leftMargin: Style.space(4)
          anchors.right: handledArrow.left
          anchors.rightMargin: Style.space(6)
          anchors.verticalCenter: parent.verticalCenter
          text: card.words.tn("card.for-you.handled", card.widget.forYouActions.length).arg(Commons.I18n.formatNumber(card.widget.forYouActions.length))
          font.pixelSize: Style.font.bodySmall
          opacity: card.faint
        }
        Plain {
          id: handledArrow
          width: Math.max(implicitWidth, Style.font.bodySmall)
          horizontalAlignment: Text.AlignHCenter
          anchors.right: parent.right
          anchors.rightMargin: Style.space(4)
          anchors.verticalCenter: parent.verticalCenter
          text: card.widget.forYouActionsOpen ? "▴" : "▾"
          font.pixelSize: Style.font.bodySmall
          opacity: card.faint
        }
        MouseArea {
          id: handledMouse
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: card.widget.forYouActionsOpen = !card.widget.forYouActionsOpen
        }
      }
      Repeater {
        model: card.widget.forYouActionsOpen ? card.widget.forYouActions : []

        delegate: Item {
          id: actRow
          required property var modelData
          width: card.width
          height: actTextCol.implicitHeight + Style.space(6)

          Column {
            id: actTextCol
            anchors.left: parent.left
            anchors.leftMargin: Style.space(4)
            anchors.right: actBtns.left
            anchors.rightMargin: Style.space(8)
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(1)

            Plain {
              width: parent.width
              text: actRow.modelData.title
              font.pixelSize: Style.font.bodySmall
              opacity: actRow.modelData.undone ? 0.45 : 0.9
            }
            Plain {
              width: parent.width
              text: actRow.modelData.undone
                ? card.formatArgs(card.words.t("card.for-you.undone"), [actRow.modelData.source])
                : actRow.modelData.dryRun
                  ? card.formatArgs(card.words.t("card.for-you.would"), [card.actionLabel(actRow.modelData.action), actRow.modelData.source, actRow.modelData.confidence])
                  : actRow.modelData.action === "done"
                    ? (actRow.modelData.evidence !== ""
                      ? card.formatArgs(card.words.t("card.for-you.autoDone"), [actRow.modelData.source, actRow.modelData.evidence, actRow.modelData.confidence])
                      : card.formatArgs(card.words.t("card.for-you.actedPlain"), [card.actionLabel(actRow.modelData.action), actRow.modelData.source]))
                    : card.formatArgs(card.words.t("card.for-you.acted"), [card.actionLabel(actRow.modelData.action), actRow.modelData.source, actRow.modelData.confidence])
              font.pixelSize: Style.font.caption
              opacity: card.faint
            }
          }
          Row {
            id: actBtns
            anchors.right: parent.right
            anchors.rightMargin: Style.space(4)
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(6)

            Plain {
              visible: actRow.modelData.dryRun && !actRow.modelData.undone
              text: card.words.t("card.for-you.apply")
              font.pixelSize: Style.font.caption
              font.bold: true
              opacity: applyMouse.containsMouse ? 1 : 0.85
              MouseArea {
                id: applyMouse
                anchors.fill: parent
                anchors.margins: -Style.space(4)
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: card.widget.actForYou(actRow.modelData.itemId, actRow.modelData.action)
              }
            }
            Plain {
              visible: actRow.modelData.dryRun && !actRow.modelData.undone
              text: card.words.t("card.for-you.keep")
              font.pixelSize: Style.font.caption
              opacity: keepMouse.containsMouse ? 1 : card.faint
              MouseArea {
                id: keepMouse
                anchors.fill: parent
                anchors.margins: -Style.space(4)
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: card.widget.undoForYou(actRow.modelData.id)
              }
            }
            Plain {
              visible: !actRow.modelData.dryRun && actRow.modelData.canUndo && !actRow.modelData.undone
              text: card.words.t("card.for-you.undo")
              font.pixelSize: Style.font.caption
              opacity: undoMouse.containsMouse ? 1 : card.faint
              MouseArea {
                id: undoMouse
                anchors.fill: parent
                anchors.margins: -Style.space(4)
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: card.widget.undoForYou(actRow.modelData.id)
              }
            }
          }
        }
      }
    }
  }

  // Settings view (right click): raw inbox events, decision model picker, and daemon restart.
  Column {
    visible: card.settings && card.widget.fresh
    width: parent.width
    spacing: Style.space(4)

    PanelSeparator { foreground: card.ink }

    Column {
      visible: card.widget.waiting > 0
      width: parent.width
      spacing: Style.space(2)

      Rectangle {
        width: parent.width
        height: waitingLine.implicitHeight + Style.space(6)
        radius: Style.cornerRadius
        color: waitingMouse.containsMouse ? Style.hoverFill : "transparent"

        Plain {
          id: waitingLine
          anchors.left: parent.left
          anchors.leftMargin: Style.space(4)
          anchors.right: waitingArrow.left
          anchors.rightMargin: Style.space(6)
          anchors.verticalCenter: parent.verticalCenter
          text: card.words.tn("card.waiting", card.widget.waiting).arg(Commons.I18n.formatNumber(card.widget.waiting))
          font.pixelSize: Style.font.bodySmall
          opacity: card.faint
        }
        Plain {
          id: waitingArrow
          width: Math.max(implicitWidth, Style.font.bodySmall)
          horizontalAlignment: Text.AlignHCenter
          anchors.right: parent.right
          anchors.rightMargin: Style.space(4)
          anchors.verticalCenter: parent.verticalCenter
          text: card.widget.arrivedOpen ? "▴" : "▾"
          font.pixelSize: Style.font.bodySmall
          opacity: card.faint
        }
        MouseArea {
          id: waitingMouse
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: card.widget.toggleArrived()
        }
      }
      Repeater {
        model: card.widget.arrivedOpen ? card.widget.arrived : []
        delegate: Column {
          required property var modelData
          width: card.width
          spacing: Style.space(1)

          Plain {
            width: parent.width
            leftPadding: Style.space(4)
            text: modelData.from !== "" ? (modelData.source + " · " + modelData.from) : modelData.source
            font.pixelSize: Style.font.caption
            opacity: card.faint
          }
          Plain {
            width: parent.width
            leftPadding: Style.space(4)
            text: modelData.line
            font.pixelSize: Style.font.bodySmall
            opacity: 0.9
          }
        }
      }
      Plain {
        visible: card.widget.arrivedOpen && card.widget.arrivedMore > 0
        width: parent.width
        leftPadding: Style.space(4)
        text: card.words.tn("card.waiting.more", card.widget.arrivedMore).arg(card.widget.arrivedMore)
        font.pixelSize: Style.font.caption
        opacity: card.faint
      }
    }

    CompactRow {
      label: card.words.t("card.decision")
      value: card.widget.decisionAnswering !== "" ? card.widget.decisionAnswering
        : card.widget.decisionChosen !== "" ? card.widget.decisionChosen
        : card.words.t("decision.none")
      glyph: card.pickingDecision ? "▴" : "▾"
      active: card.pickingDecision
      dimValue: card.widget.decisionAnswering === "" && card.widget.decisionChosen === ""
      onActivated: card.pickingDecision = !card.pickingDecision
    }
    Column {
      visible: card.pickingDecision
      width: parent.width
      spacing: Style.space(4)

      Flow {
        width: parent.width
        spacing: Style.space(4)

        PillButton {
          text: card.words.t("card.model.local")
          active: card.widget.decisionIsLocal && card.widget.decisionChosen === ""
          onClicked: { card.widget.chooseDecisionLocal(); card.pickingDecision = false }
        }
        Repeater {
          model: card.widget.decisionProviders

          delegate: PillButton {
            required property string modelData
            text: modelData
            active: modelData === card.widget.decisionShowing
            onClicked: { card.widget.decisionProvider = modelData }
          }
        }
      }
      ListView {
        id: decisionList
        visible: card.listedDecisions.length > 0
        width: parent.width
        height: card.listHeight(count, spacing)
        spacing: Style.space(2)
        clip: true
        boundsBehavior: Flickable.StopAtBounds
        model: card.listedDecisions

        delegate: Rectangle {
          id: decisionRow
          required property string modelData
          readonly property bool inUse: card.widget.decisionChosen === card.widget.decisionShowing + "/" + modelData

          width: decisionList.width
          height: card.rowHeight
          radius: Style.cornerRadius
          color: decisionRowMouse.containsMouse ? Style.hoverFill : "transparent"
          border.width: 1
          border.color: Qt.alpha(card.ink, decisionRow.inUse ? 0.6 : 0.18)

          Plain {
            anchors.left: parent.left
            anchors.right: parent.right
            anchors.leftMargin: Style.spacing.controlPaddingX
            anchors.rightMargin: Style.spacing.controlPaddingX
            anchors.verticalCenter: parent.verticalCenter
            text: decisionRow.modelData
            font.pixelSize: Style.font.bodySmall
            font.bold: decisionRow.inUse
          }
          MouseArea {
            id: decisionRowMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: { card.widget.chooseDecision(card.widget.decisionShowing, decisionRow.modelData); card.pickingDecision = false }
          }
        }
      }
    }

    Row {
      width: parent.width
      spacing: Style.space(6)
      layoutDirection: Qt.RightToLeft

      PillButton {
        text: card.words.t("card.restart")
        onClicked: card.widget.restart()
      }
      PillButton {
        text: card.words.t("card.for-you.refresh")
        onClicked: { card.widget.settingsOpen = false; card.widget.refreshForYou() }
      }
    }
  }
}
