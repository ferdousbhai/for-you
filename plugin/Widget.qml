// For you in the bar: neutral inbox glyph at rest, with a corner urgent red dot
// whenever curated items wait. for-youd writes $XDG_RUNTIME_DIR/for-you/state.json
// (liveness + counts) and $XDG_RUNTIME_DIR/for-you/feed.json (top curated items +
// recent actions, updated only when feed/actions change); this widget watches both
// via FileView for 0 ms hover/click open and zero read subprocesses.
//
// Hover previews curated items when items wait; left click toggles the pinned
// For you card; right click opens the settings view (decision model switcher,
// recent inbox events, restart daemon).
import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui

BarWidget {
  id: root
  moduleName: "ferdousbhai.for-you"
  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  readonly property int oldAfter: 120
  readonly property int maxStateBytes: 65536
  readonly property int maxFeedBytes: 524288
  readonly property int maxCliBytes: 262144
  property string folder: Quickshell.env("XDG_RUNTIME_DIR") ? Quickshell.env("XDG_RUNTIME_DIR") + "/for-you" : ""
  readonly property int nameLength: 64

  // What for-youd last wrote: { at, forYou, inbox, decisionModel: false | { where, name, chosen },
  // agentCommand: null | [...], handleAllCommand: null | [...], failing: [source, ...] }.
  property var said: ({})
  property bool fresh: false
  property string lastStateBody: ""
  property bool feedLive: false
  property string lastFeedBody: ""

  function clipped(value, length) {
    if (typeof value !== "string") return ""
    return value.replace(/[\x00-\x1f\x7f]+/g, " ").trim().slice(0, length)
  }
  function cleanCommand(raw) {
    if (!Array.isArray(raw) || raw.length === 0 || raw.length > 16) return []
    var out = []
    for (var i = 0; i < raw.length; i++) {
      var part = String(raw[i] || "")
      if (part === "" || part.length > 256 || /[\x00-\x1f\x7f]/.test(part)) return []
      if (i === 0 && part[0] === "-") return []
      out.push(part)
    }
    return out
  }

  readonly property int forYouCount: fresh ? Math.max(0, Math.min(999, Math.floor(Number(said.forYou) || 0))) : 0
  readonly property int immediateCount: fresh ? Math.max(0, Math.min(999, Math.floor(Number(said.immediate) || 0))) : 0
  readonly property string immediateAlertId: fresh && typeof said.immediateAlertId === "string" ? clipped(said.immediateAlertId, 260) : ""
  readonly property int waiting: fresh ? Math.max(0, Math.min(999, Math.floor(Number(said.inbox) || 0))) : 0
  readonly property int waitsCount: fresh ? Math.max(0, Math.min(999, Math.floor(Number(said.waits) || 0))) : 0
  // Sources whose event watcher is down, by name.
  readonly property string failing: fresh && Array.isArray(said.failing) ? said.failing.slice(0, 16).map(name => clipped(name, 32)).join(", ") : ""
  readonly property bool forYouWaiting: fresh && forYouCount > 0
  readonly property bool immediateWaiting: fresh && immediateCount > 0
  property bool stateInitialized: false
  property string seenAlertId: ""
  property bool immediatePeeking: false
  readonly property var agentCommand: fresh ? cleanCommand(said.agentCommand) : []
  readonly property var handleAllCommand: fresh ? cleanCommand(said.handleAllCommand) : []

  readonly property string decisionAnswering: fresh && said.decisionModel && typeof said.decisionModel === "object" ? clipped(said.decisionModel.name, nameLength) : ""
  readonly property string decisionWhere: fresh && said.decisionModel && typeof said.decisionModel === "object" ? clipped(said.decisionModel.where, 16) : ""
  readonly property bool decisionIsLocal: decisionWhere === "local"
  readonly property string decisionChosen: fresh && said.decisionModel && typeof said.decisionModel === "object" ? clipped(said.decisionModel.chosen, 200) : ""

  function read(text) {
    var raw = String(text || "")
    if (raw.length > root.maxStateBytes) raw = ""
    var atMatch = /(?:^|[{,\s])"at"\s*:\s*(\d+)/.exec(raw)
    var at = atMatch ? Number(atMatch[1]) : 0
    var left = at > 0 ? Math.min(root.oldAfter, at + root.oldAfter - Date.now() / 1000) : 0
    var nextFresh = left > 0
    var body = atMatch ? raw.replace(/(^|[{,\s])"at"\s*:\s*\d+/, "$1\"at\":0") : raw
    if (!(nextFresh && root.fresh && body === root.lastStateBody)) {
      var parsed
      try { parsed = JSON.parse(raw) } catch (e) { parsed = {} }
      if (!parsed || typeof parsed !== "object") parsed = {}
      var parsedAt = Number(parsed.at)
      if (parsedAt !== at) {
        left = parsedAt > 0 ? Math.min(root.oldAfter, parsedAt + root.oldAfter - Date.now() / 1000) : 0
        nextFresh = left > 0
      }
      root.lastStateBody = body
      root.said = parsed
      root.fresh = nextFresh
      var nextImm = nextFresh ? Math.max(0, Math.floor(Number(parsed.immediate) || 0)) : 0
      var nextAlertId = nextFresh && typeof parsed.immediateAlertId === "string" ? root.clipped(parsed.immediateAlertId, 260) : ""
      if (!root.stateInitialized) {
        root.stateInitialized = true
        root.seenAlertId = nextAlertId
      } else if (nextFresh && nextImm > 0 && nextAlertId !== "" && nextAlertId !== root.seenAlertId) {
        root.seenAlertId = nextAlertId
        feedView.reload()
        root.triggerImmediatePeek()
      } else if (nextAlertId !== "") {
        root.seenAlertId = nextAlertId
      }
      if (!nextFresh) {
        root.lastForYouAtMs = 0
        root.feedLive = false
        root.lastFeedBody = ""
        root.forYouWaits = []
        root.immediatePeeking = false
        immediatePeekTimer.stop()
      } else if (!root.feedLive) {
        feedView.reload()
      }
    }
    if (nextFresh) {
      old.interval = Math.max(1000, Math.ceil(left * 1000))
      old.restart()
    } else {
      old.stop()
    }
  }

  function readFeed(text) {
    var raw = String(text || "")
    if (raw.trim() === "" || raw.length > root.maxFeedBytes) {
      root.feedLive = false
      root.lastFeedBody = ""
      return
    }
    if (root.feedLive && raw === root.lastFeedBody) return
    if (root.parseForYou(raw)) {
      root.lastFeedBody = raw
      root.feedLive = true
      root.lastForYouAtMs = Date.now()
    } else {
      root.feedLive = false
      root.lastFeedBody = ""
    }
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
  FileView {
    id: feedView
    path: root.folder !== "" ? root.folder + "/feed.json" : ""
    watchChanges: root.folder !== ""
    printErrors: false
    onLoaded: root.readFeed(feedView.text())
    onLoadFailed: root.readFeed("")
    onFileChanged: reload()
  }
  Timer {
    id: old
    onTriggered: view.reload()
  }
  Process {
    running: root.folder !== ""
    command: ["mkdir", "-p", "-m", "700", "--", root.folder]
    onExited: {
      view.reload()
      feedView.reload()
    }
  }

  Commons.Translations { id: strings; directory: Qt.resolvedUrl("i18n") }

  property bool popupOpen: false
  property bool hoverPreview: false
  property bool settingsOpen: false
  readonly property bool hasHoverContent: fresh && forYouCount > 0

  function close() {
    hoverOpenTimer.stop()
    hoverCloseTimer.stop()
    immediatePeekTimer.stop()
    immediatePeeking = false
    popupOpen = false
    hoverPreview = false
    settingsOpen = false
  }

  function triggerImmediatePeek() {
    // Never steal focus or override a click-pinned card or active neighbor popout.
    if (root.popupOpen && !root.hoverPreview) return
    if (root.bar && root.bar.activePopout && root.bar.activePopout !== root) return
    if (root.bar) root.bar.hideTooltip(button)
    hoverCloseTimer.stop()
    root.settingsOpen = false
    root.hoverPreview = true
    root.immediatePeeking = true
    root.popupOpen = true
    immediatePeekTimer.restart()
  }

  Timer {
    id: immediatePeekTimer
    interval: 6000
    onTriggered: {
      if (!root.popupOpen || !root.hoverPreview) {
        root.immediatePeeking = false
        return
      }
      if (popup.containsMouse || button.tooltipHovered) {
        immediatePeekTimer.restart()
      } else {
        root.immediatePeeking = false
        root.close()
      }
    }
  }

  property double lastForYouAtMs: 0
  function loadForYou(force) {
    if (!fresh || loadingForYou.running) return
    if (feedLive && !force) return
    if (!force && lastForYouAtMs > 0 && (Date.now() - lastForYouAtMs) < 1000) return
    loadingForYou.running = true
  }
  function loadDecisionModels() {
    if (fresh) listingDecisions.running = true
  }

  onPopupOpenChanged: {
    if (popupOpen && fresh) {
      if (!settingsOpen && !feedLive) loadForYou(false)
    } else if (!popupOpen) {
      hoverOpenTimer.stop()
      hoverCloseTimer.stop()
      immediatePeekTimer.stop()
      immediatePeeking = false
      hoverPreview = false
      settingsOpen = false
      arrivedOpen = false
      forYouActionsOpen = false
      forYouWaitsOpen = false
      forYouError = ""
    }
  }

  Timer {
    id: hoverOpenTimer
    interval: 180
    onTriggered: {
      if (!root.hasHoverContent || !button.tooltipHovered || root.popupOpen) return
      if (root.bar && root.bar.activePopout && root.bar.activePopout !== root) return
      if (root.bar) root.bar.hideTooltip(button)
      root.settingsOpen = false
      root.hoverPreview = true
      root.popupOpen = true
    }
  }
  Timer {
    id: hoverCloseTimer
    interval: 280
    onTriggered: {
      if (root.popupOpen && root.hoverPreview && !button.tooltipHovered && !popup.containsMouse) {
        root.close()
      }
    }
  }
  function updateHoverState() {
    if (button.tooltipHovered) {
      hoverCloseTimer.stop()
      if (!root.popupOpen && root.hasHoverContent) {
        if (root.bar && root.bar.activePopout && root.bar.activePopout !== root) return
        if (!root.feedLive) root.loadForYou(false)
        hoverOpenTimer.restart()
      }
    } else {
      hoverOpenTimer.stop()
      if (root.popupOpen && root.hoverPreview && !popup.containsMouse) {
        hoverCloseTimer.restart()
      }
    }
  }
  Connections {
    target: button
    function onTooltipHoveredChanged() { root.updateHoverState() }
  }
  Connections {
    target: popup
    function onContainsMouseChanged() {
      if (popup.containsMouse) {
        hoverCloseTimer.stop()
      } else if (root.popupOpen && root.hoverPreview && !button.tooltipHovered) {
        if (root.immediatePeeking && immediatePeekTimer.running) return
        hoverCloseTimer.restart()
      }
    }
  }

  // Available decision models (`for-you decide model list --json`) for the settings picker.
  property var decisionModels: []
  readonly property var decisionProviders: {
    var seen = []
    for (var i = 0; i < decisionModels.length; i++) if (seen.indexOf(decisionModels[i].provider) === -1) seen.push(decisionModels[i].provider)
    return seen
  }
  property string decisionProvider: ""
  readonly property string decisionShowing: decisionProvider !== "" && decisionProviders.indexOf(decisionProvider) !== -1 ? decisionProvider
    : decisionChosen.indexOf("/") > 0 && decisionProviders.indexOf(decisionChosen.slice(0, decisionChosen.indexOf("/"))) !== -1 ? decisionChosen.slice(0, decisionChosen.indexOf("/"))
    : decisionProviders.length > 0 ? decisionProviders[0] : ""
  function decisionModelsOf(name) {
    var out = []
    for (var i = 0; i < decisionModels.length; i++) if (decisionModels[i].provider === name) out.push(decisionModels[i].model)
    if (decisionChosen.indexOf(name + "/") === 0) {
      var used = decisionChosen.slice(name.length + 1), at = out.indexOf(used)
      if (at > 0) out.splice(at, 1)
      if (at !== 0) out.unshift(used)
    }
    return out
  }
  Process {
    id: listingDecisions
    command: ["for-you", "decide", "model", "--json"]
    stdout: StdioCollector {
      onStreamFinished: {
        var kept = []
        var raw = String(text || "")
        if (raw.length <= root.maxCliBytes) {
          try {
            var listed = JSON.parse(raw).latest
            for (var i = 0; Array.isArray(listed) && i < listed.length && kept.length < 128; i++) {
              var provider = String(listed[i].provider || ""), model = String(listed[i].model || "")
              if (/^[A-Za-z0-9][A-Za-z0-9._:@-]{0,63}$/.test(provider) && /^[A-Za-z0-9@~][A-Za-z0-9._:@\/~-]{0,119}$/.test(model)) {
                kept.push({ provider: provider, model: model })
              }
            }
          } catch (e) { kept = [] }
        }
        root.decisionModels = kept
      }
    }
  }

  // Curated For you items (`for-you --json`).
  property var forYouItems: []
  property var forYouActions: []
  property var forYouWaits: []
  property bool forYouActionsOpen: false
  property bool forYouWaitsOpen: false
  property int forYouMore: 0
  property bool forYouRefreshing: false
  property string forYouError: ""

  function validForYouAction(name) {
    var clean = String(name || "").trim()
    return ["archive", "spam", "trash", "block"].indexOf(clean) !== -1 ? clean : ""
  }
  function validForYouLoggedAction(name) {
    var clean = String(name || "").trim()
    return clean === "done" ? "done" : validForYouAction(clean)
  }
  function cleanForYouId(id) {
    var clean = String(id || "").trim()
    if (clean.length === 0 || clean.length > 200 || clean[0] === "-" || /[\x00-\x1f\x7f]/.test(clean)) return ""
    return clean
  }
  function parseForYou(text) {
    var kept = [], logged = [], activeWaits = [], hasWaits = false, all = 0
    var raw = String(text || "")
    if (raw.length > root.maxFeedBytes) return false
    try {
      var parsed = JSON.parse(raw)
      if (!parsed || typeof parsed !== "object" || !Array.isArray(parsed.items)) return false
      var items = parsed.items
      var rawTotal = Number(parsed.total)
      all = isFinite(rawTotal) && rawTotal >= items.length ? Math.floor(rawTotal) : items.length
      for (var i = 0; i < items.length && kept.length < 12; i++) {
        var entry = items[i] && typeof items[i] === "object" ? items[i] : {}
        var id = root.clipped(entry.id, 200)
        if (id === "") continue
        var openObj = entry.open && typeof entry.open === "object" ? entry.open : null
        var hasOpen = !!(openObj && (
          (openObj.kind === "app" && typeof openObj.app === "string" && openObj.app !== "" && typeof openObj.id === "string" && openObj.id !== "") ||
          (openObj.kind === "url" && typeof openObj.url === "string" && openObj.url !== "") ||
          (openObj.kind === "file" && typeof openObj.path === "string" && openObj.path !== "")
        ))
        var canArchive = Array.isArray(entry.actions) && entry.actions.indexOf("archive") !== -1
        kept.push({
          id: id,
          kind: root.clipped(entry.kind, 24),
          source: root.clipped(entry.source, 32),
          from: root.clipped(entry.from, 60),
          title: root.clipped(entry.title, 160),
          due: root.clipped(entry.due, 16),
          immediate: entry.immediate === true,
          canOpen: hasOpen,
          canArchive: canArchive
        })
      }
      var actions = parsed.recentActions
      for (var j = 0; Array.isArray(actions) && j < actions.length && logged.length < 12; j++) {
        var act = actions[j] && typeof actions[j] === "object" ? actions[j] : {}
        var actId = root.clipped(act.id, 64)
        var actName = root.validForYouLoggedAction(act.action)
        if (actId === "" || actName === "") continue
        var conf = Math.max(0, Math.min(100, Math.round((Number(act.confidence) || 0) * 100)))
        logged.push({
          id: actId,
          itemId: root.clipped(act.itemId, 200),
          source: root.clipped(act.source, 32),
          action: actName,
          title: root.clipped(act.title, 140),
          confidence: conf,
          evidence: root.clipped(act.evidence, 64),
          dryRun: act.dryRun === true,
          undone: act.undone === true,
          canUndo: act.canUndo === true
        })
      }
      if (Array.isArray(parsed.waits)) {
        hasWaits = true
        for (var k = 0; k < parsed.waits.length && activeWaits.length < 12; k++) {
          var w = parsed.waits[k] && typeof parsed.waits[k] === "object" ? parsed.waits[k] : {}
          var wid = root.cleanForYouId(w.id)
          var wwhen = root.clipped(w.when, 160)
          if (wid === "" || wwhen === "") continue
          var wsrc = []
          if (Array.isArray(w.sources)) {
            for (var s = 0; s < w.sources.length && wsrc.length < 6; s++) {
              var sn = root.clipped(w.sources[s], 24)
              if (sn !== "") wsrc.push(sn)
            }
          }
          activeWaits.push({
            id: wid,
            when: wwhen,
            status: root.clipped(w.status, 16),
            sources: wsrc.join(", "),
            expires: root.clipped(w.expires, 16)
          })
        }
      }
    } catch (e) { return false }
    root.forYouItems = kept
    root.forYouActions = logged
    if (hasWaits) root.forYouWaits = activeWaits
    root.forYouMore = Math.max(0, all - kept.length)
    if (root.popupOpen && root.hoverPreview && kept.length === 0 && logged.length === 0 && root.forYouWaits.length === 0) {
      root.close()
    }
    return true
  }

  onForYouCountChanged: {
    if (forYouCount === 0) {
      if (!feedLive) {
        forYouItems = []
        forYouMore = 0
      }
      if (popupOpen && !settingsOpen && !updatingItem.running && itemQueue.length === 0) {
        if (hoverPreview && forYouActions.length === 0) close()
        else if (!feedLive) loadingForYou.running = true
      }
    } else if (popupOpen && !settingsOpen && !feedLive) {
      loadingForYou.running = true
    }
  }

  Process {
    id: loadingForYou
    command: ["for-you", "--json"]
    stdout: StdioCollector {
      onStreamFinished: {
        root.lastForYouAtMs = Date.now()
        root.parseForYou(text)
      }
    }
  }
  Process {
    id: refreshingForYou
    command: ["for-you", "--refresh", "--json"]
    onExited: root.forYouRefreshing = false
    stdout: StdioCollector {
      onStreamFinished: root.parseForYou(text)
    }
  }
  function refreshForYou() {
    if (!fresh || refreshingForYou.running) return
    forYouRefreshing = true
    refreshingForYou.running = true
  }

  Process {
    id: openingForYou
    property bool failed: false
    property string lastErr: ""
    stderr: StdioCollector {
      onStreamFinished: {
        openingForYou.lastErr = root.clipped(String(text).replace(/\s+/g, " ").trim(), 160)
        if (openingForYou.failed && openingForYou.lastErr !== "") root.forYouError = openingForYou.lastErr
      }
    }
    onExited: function(code) {
      openingForYou.failed = code !== 0
      if (code !== 0) {
        root.forYouError = openingForYou.lastErr || ("Open failed (exit " + code + ")")
        root.settingsOpen = false
        root.hoverPreview = false
        root.popupOpen = true
      } else {
        root.forYouError = ""
      }
    }
  }
  function openForYou(id) {
    var clean = cleanForYouId(id)
    if (clean === "" || openingForYou.running) return
    forYouError = ""
    openingForYou.failed = false
    openingForYou.lastErr = ""
    close()
    openingForYou.command = ["for-you", "open", "-q", "--", clean]
    openingForYou.running = true
  }

  property var itemQueue: []
  Process {
    id: updatingItem
    property bool failed: false
    property string lastErr: ""
    stderr: StdioCollector {
      onStreamFinished: {
        updatingItem.lastErr = root.clipped(String(text).replace(/\s+/g, " ").trim(), 160)
        if (updatingItem.failed && updatingItem.lastErr !== "") root.forYouError = updatingItem.lastErr
      }
    }
    onExited: function(code) {
      updatingItem.failed = code !== 0
      if (code !== 0) {
        root.forYouError = updatingItem.lastErr || ("Action failed (exit " + code + ")")
        if (root.feedLive && root.lastFeedBody !== "") root.parseForYou(root.lastFeedBody)
      }
      if (root.itemQueue.length > 0) root.drainItemQueue()
      else if (root.popupOpen && !root.feedLive) loadingForYou.running = true
    }
  }
  function drainItemQueue() {
    if (updatingItem.running || itemQueue.length === 0) return
    var next = itemQueue[0]
    itemQueue = itemQueue.slice(1)
    updatingItem.failed = false
    updatingItem.lastErr = ""
    updatingItem.command = next.op === "snooze"
      ? ["for-you", "snooze", "-q", "--", next.id]
      : next.op === "archive"
        ? ["for-you", "act", "-q", "--", next.id, "archive"]
        : next.op === "not_urgent"
          ? ["for-you", "act", "-q", "--", next.id, "not_urgent"]
          : next.op === "dismiss"
            ? ["for-you", "dismiss", "-q", "--", next.id]
            : ["for-you", "done", "-q", "--", next.id]
    updatingItem.running = true
  }
  function queueForYou(id, op) {
    var clean = cleanForYouId(id)
    if (clean === "") return
    forYouError = ""
    if (op === "not_urgent") {
      root.forYouItems = root.forYouItems.map(function(item) {
        if (item.id !== clean) return item
        return {
          id: item.id,
          kind: item.kind,
          source: item.source,
          from: item.from,
          title: item.title,
          due: item.due,
          immediate: false,
          canOpen: item.canOpen,
          canArchive: item.canArchive
        }
      })
    } else {
      root.forYouItems = root.forYouItems.filter(function(item) { return item.id !== clean })
    }
    itemQueue = itemQueue.concat([{ id: clean, op: op }])
    drainItemQueue()
  }
  function doneForYou(id) { queueForYou(id, "done") }
  function dismissForYou(id) { queueForYou(id, "dismiss") }
  function notUrgentForYou(id) { queueForYou(id, "not_urgent") }
  function archiveForYou(id) { queueForYou(id, "archive") }
  function snoozeForYou(id) { queueForYou(id, "snooze") }

  Process {
    id: actingForYou
    property bool failed: false
    property string lastErr: ""
    stderr: StdioCollector {
      onStreamFinished: {
        actingForYou.lastErr = root.clipped(String(text).replace(/\s+/g, " ").trim(), 160)
        if (actingForYou.failed && actingForYou.lastErr !== "") root.forYouError = actingForYou.lastErr
      }
    }
    onExited: function(code) {
      actingForYou.failed = code !== 0
      if (code !== 0) root.forYouError = actingForYou.lastErr || ("Action failed (exit " + code + ")")
      else root.forYouError = ""
      if (root.popupOpen && !root.feedLive) loadingForYou.running = true
    }
  }
  function actForYou(id, action) {
    var cleanId = cleanForYouId(id)
    var cleanAction = validForYouAction(action)
    if (cleanId === "" || cleanAction === "" || actingForYou.running) return
    forYouError = ""
    actingForYou.failed = false
    actingForYou.lastErr = ""
    actingForYou.command = ["for-you", "act", "-q", "--", cleanId, cleanAction]
    actingForYou.running = true
  }

  Process {
    id: undoingForYou
    property bool failed: false
    property string lastErr: ""
    stderr: StdioCollector {
      onStreamFinished: {
        undoingForYou.lastErr = root.clipped(String(text).replace(/\s+/g, " ").trim(), 160)
        if (undoingForYou.failed && undoingForYou.lastErr !== "") root.forYouError = undoingForYou.lastErr
      }
    }
    onExited: function(code) {
      undoingForYou.failed = code !== 0
      if (code !== 0) root.forYouError = undoingForYou.lastErr || ("Undo failed (exit " + code + ")")
      else root.forYouError = ""
      if (root.popupOpen && !root.feedLive) loadingForYou.running = true
    }
  }
  function undoForYou(actionId) {
    var clean = cleanForYouId(actionId)
    if (clean === "" || undoingForYou.running) return
    forYouError = ""
    undoingForYou.failed = false
    undoingForYou.lastErr = ""
    undoingForYou.command = ["for-you", "undo", "-q", "--", clean]
    undoingForYou.running = true
  }

  Process {
    id: cancellingWait
    property bool failed: false
    property string lastErr: ""
    stderr: StdioCollector {
      onStreamFinished: {
        cancellingWait.lastErr = root.clipped(String(text).replace(/\s+/g, " ").trim(), 160)
        if (cancellingWait.failed && cancellingWait.lastErr !== "") root.forYouError = cancellingWait.lastErr
      }
    }
    onExited: function(code) {
      cancellingWait.failed = code !== 0
      if (code !== 0) {
        root.forYouError = cancellingWait.lastErr || ("Cancel wait failed (exit " + code + ")")
        if (root.feedLive && root.lastFeedBody !== "") root.parseForYou(root.lastFeedBody)
      } else {
        root.forYouError = ""
      }
    }
  }
  function cancelWait(waitId) {
    var clean = cleanForYouId(waitId)
    if (clean === "" || cancellingWait.running) return
    forYouError = ""
    cancellingWait.failed = false
    cancellingWait.lastErr = ""
    root.forYouWaits = root.forYouWaits.filter(function(w) { return w.id !== clean })
    cancellingWait.command = ["for-you", "wait", "remove", "-q", "--", clean]
    cancellingWait.running = true
  }

  // Agent-agnostic handoff: passes only the validated item id or static prompt via direct argv.
  readonly property bool forYouHandling: handlingForYou.running
  Process {
    id: handlingForYou
    environment: ({ MALLOC_CONF: null })
    property string lastErr: ""
    stderr: StdioCollector {
      onStreamFinished: {
        var msg = String(text || "").trim().replace(/\s+/g, " ")
        if (msg !== "") handlingForYou.lastErr = root.clipped(msg, 160)
      }
    }
    onExited: function(code) {
      if (code !== 0) root.forYouError = handlingForYou.lastErr || ("Handle all failed (exit " + code + ")")
      else root.forYouError = ""
      if (root.popupOpen && !root.feedLive) loadingForYou.running = true
    }
  }
  function formatAgentCommand(template, prompt) {
    var replaced = false
    var out = []
    for (var i = 0; i < template.length; i++) {
      var part = String(template[i])
      if (part.indexOf("{prompt}") !== -1) {
        out.push(part.split("{prompt}").join(prompt))
        replaced = true
      } else {
        out.push(part)
      }
    }
    if (!replaced) out.push(prompt)
    return out
  }

  function handleAllForYou() {
    if (!fresh || forYouCount <= 0 || handleAllCommand.length === 0 || handlingForYou.running) return
    forYouError = ""
    handlingForYou.lastErr = ""
    close()
    handlingForYou.command = formatAgentCommand(
      handleAllCommand,
      "Handle all For you items: run `for-you --refresh --json` and walk through them one by one (follow the `for-you` skill)."
    )
    handlingForYou.running = true
  }

  function prefillForYou(id) {
    var cleanId = cleanForYouId(id)
    if (cleanId === "" || agentCommand.length === 0) return
    close()
    Quickshell.execDetached({
      command: ["for-you", "act", "-q", "--", cleanId, "handle"],
      environment: ({ MALLOC_CONF: null })
    })
    Quickshell.execDetached({
      command: formatAgentCommand(agentCommand, "Regarding For you item " + cleanId + ": "),
      environment: ({ MALLOC_CONF: null })
    })
  }

  // Waiting raw inbox events (shown in the settings card when For you is empty).
  property var arrived: []
  property int arrivedMore: 0
  property bool arrivedOpen: false
  function toggleArrived() {
    arrivedOpen = !arrivedOpen
    if (arrivedOpen) askingInbox.running = true
  }
  onWaitingChanged: {
    if (waiting === 0) {
      arrivedOpen = false
      arrived = []
    } else if (arrivedOpen) {
      askingInbox.running = true
    }
  }
  Process {
    id: askingInbox
    command: ["for-you", "inbox", "--json"]
    stdout: StdioCollector {
      onStreamFinished: {
        var kept = [], all = 0
        var raw = String(text || "")
        if (raw.length <= root.maxCliBytes) {
          try {
            var items = JSON.parse(raw).items
            all = Array.isArray(items) ? items.length : 0
            for (var i = Math.max(0, all - 8); i < all; i++) {
              var item = items[i] && typeof items[i] === "object" ? items[i] : {}
              kept.push({ source: root.clipped(item.source, 32), from: root.clipped(item.from, 80), line: root.clipped(item.line, 160) })
            }
          } catch (e) { kept = []; all = 0 }
        }
        root.arrived = kept
        root.arrivedMore = Math.max(0, all - kept.length)
      }
    }
  }

  Process { id: choosingDecision }
  function chooseDecision(provider, model) {
    var cleanProvider = String(provider), cleanModel = String(model)
    if (!/^[A-Za-z0-9][A-Za-z0-9._:@-]{0,63}$/.test(cleanProvider) || !/^[A-Za-z0-9@~][A-Za-z0-9._:@\/~-]{0,119}$/.test(cleanModel)) return
    choosingDecision.running = false
    choosingDecision.command = ["for-you", "decide", "model", "-q", "--", cleanProvider + "/" + cleanModel]
    choosingDecision.running = true
  }
  function chooseDecisionLocal() {
    choosingDecision.running = false
    choosingDecision.command = ["for-you", "decide", "model", "-q", "local"]
    choosingDecision.running = true
  }

  Process { id: restarting; command: ["systemctl", "--user", "restart", "for-youd.service"] }
  function restart() {
    close()
    restarting.running = true
  }

  property real breath: 1
  readonly property bool breathing: root.immediateWaiting && Style.duration(1) > 0
  onBreathingChanged: if (!breathing) breath = 1
  SequentialAnimation on breath {
    running: root.breathing
    loops: Animation.Infinite
    NumberAnimation { to: 0.42; duration: Style.duration(1050); easing.type: Easing.InOutSine }
    NumberAnimation { to: 1; duration: Style.duration(1050); easing.type: Easing.InOutSine }
  }

  WidgetButton {
    id: button
    readonly property color urgentColor: root.bar ? root.bar.urgent : Commons.Color.urgent
    anchors.fill: parent
    bar: root.bar
    // md-inbox_full (U+F1272) when items wait, md-inbox (U+F0687) when empty or away.
    text: root.forYouWaiting ? "󱉲" : "󰚇"
    active: root.immediateWaiting
    activeColor: Qt.rgba(button.urgentColor.r, button.urgentColor.g, button.urgentColor.b, root.breath)
    dimmed: !root.fresh
    tooltipText: root.hasHoverContent || root.popupOpen ? ""
      : !root.fresh ? strings.t("state.away")
      : strings.t("state.empty")
    onPressed: function(mouseButton) {
      hoverOpenTimer.stop()
      hoverCloseTimer.stop()
      immediatePeekTimer.stop()
      root.immediatePeeking = false
      if (mouseButton === Qt.RightButton) {
        if (root.popupOpen && !root.settingsOpen) {
          root.hoverPreview = false
          root.settingsOpen = true
        } else {
          root.hoverPreview = false
          root.settingsOpen = !root.popupOpen
          root.popupOpen = !root.popupOpen
        }
      } else if (mouseButton === Qt.LeftButton) {
        if (root.popupOpen && !root.hoverPreview && !root.settingsOpen) {
          root.close()
        } else {
          root.settingsOpen = false
          root.hoverPreview = false
          root.popupOpen = true
          if (root.fresh && !root.feedLive) root.loadForYou(true)
        }
      }
    }

    Item {
      anchors.centerIn: parent
      width: button.iconPaintedWidth > 0 ? button.iconPaintedWidth : Style.bar.iconSize
      height: button.iconPaintedHeight > 0 ? button.iconPaintedHeight : Style.bar.iconSize
      scale: button.pressScale

      Rectangle {
        id: forYouDot
        readonly property real size: Math.max(4, Math.round(Style.bar.iconSize * 0.34))
        width: size
        height: size
        radius: width / 2
        anchors.top: parent.top
        anchors.topMargin: -Math.round(size * 0.45)
        anchors.right: parent.right
        anchors.rightMargin: -Math.round(size * 0.85)
        color: button.urgentColor
        opacity: (root.forYouWaiting && !root.immediateWaiting) ? 1 : 0
        visible: opacity > 0
        Behavior on opacity {
          NumberAnimation { duration: Style.duration(160); easing.type: Easing.OutCubic }
        }
      }
    }
  }

  property alias panel: card

  PopupCard {
    id: popup
    anchorItem: root
    bar: root.bar
    owner: root
    open: root.popupOpen
    triggerMode: root.hoverPreview ? "hover" : "click"
    contentWidth: popup.fittedContentWidth(Style.space(400))
    contentHeight: popup.fittedContentHeight(card.implicitHeight)

    Flickable {
      anchors.fill: parent
      contentWidth: width
      contentHeight: card.implicitHeight
      clip: true
      boundsBehavior: Flickable.StopAtBounds
      flickableDirection: Flickable.VerticalFlick
      interactive: contentHeight > height

      Card {
        id: card
        width: parent.width
        widget: root
        words: strings
      }
    }
  }
}
