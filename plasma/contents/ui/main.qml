import QtQuick
import QtQuick.Controls as QQC2
import QtQuick.Layouts
import QtQuick.Shapes
import org.kde.kirigami as Kirigami
import org.kde.plasma.components as PlasmaComponents
import org.kde.plasma.plasmoid
import org.kde.plasma.plasma5support as Plasma5Support

PlasmoidItem {
    id: root
    readonly property bool russian: Qt.locale().name.startsWith("ru")
    readonly property real inset: Kirigami.Units.largeSpacing + Kirigami.Units.smallSpacing

    property var accounts: []
    property var revealedEmails: []
    property string openLine: ""
    property real openedAt: 0
    readonly property var panel: panelModel(accounts)
    property real now: Date.now() / 1000
    property real quotaNow: Date.now() / 1000
    property real snapshotUpdatedAt: 0
    // shortcut: default staleness interval, use the configured interval when snapshots expose it.
    readonly property bool snapshotStale: now - snapshotUpdatedAt > 900
    property string stateMessage: (root.russian ? "Загрузка квот…" : qsTr("Reading quota data…"))
    property var panelPreferences: null
    readonly property string preferenceSeparator: "\n=== agentdeck panel preferences ===\n"
    readonly property string readCommand: "sh -c 'cat -- \"${AGENTDECK_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/agentdeck}/usage/state.json\" || exit;"
        + " printf \"\\n=== agentdeck panel preferences ===\\n\";"
        + " prefs=\"${AGENTDECK_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/agentdeck}/ai-usage-visibility.json\";"
        + " d=\"${prefs%/*}\"; if [ -e \"$prefs\" ] || [ -L \"$prefs\" ]; then cat -- \"$prefs\" 2>/dev/null || printf \"null\";"
        + " elif [ -x \"$d\" ]; then printf \"{}\"; elif [ ! -e \"$d\" ] && [ ! -L \"$d\" ]; then printf \"{}\"; else printf \"null\"; fi'"
    readonly property var providerLabels: ({
        codex: "Codex", claude: "Claude", antigravity: "Antigravity", "opencode-go": "OpenCode Go",
        openrouter: "OpenRouter", vercel: "Vercel"
    })
    // Short names keep "provider · scope" rows narrow enough for eight rings.
    readonly property var lineLabels: ({ antigravity: "AGY" })
    toolTipMainText: (root.russian ? "Квоты ИИ" : qsTr("AI Usage"))

    component PlainToolTip: PlasmaComponents.ToolTip {
        id: tip
        contentItem: Item {
            readonly property real maxTextWidth: Kirigami.Units.gridUnit * 14
            implicitWidth: Math.min(label.contentWidth, maxTextWidth)
            implicitHeight: label.implicitHeight
            PlasmaComponents.Label {
                id: label
                text: tip.text
                textFormat: Text.PlainText
                wrapMode: Text.Wrap
                font: tip.font
                Kirigami.Theme.colorSet: Kirigami.Theme.Tooltip
                Kirigami.Theme.inherit: false
                onLineLaidOut: line => {
                    if (line.implicitWidth > parent.maxTextWidth)
                        line.width = parent.maxTextWidth
                }
            }
        }
    }

    function panelRows(accounts, prefs) {
        const groups = []
        for (const account of accounts) {
            if (!account || typeof account.provider !== "string")
                continue
            let group = groups.find(group => group.provider === account.provider)
            if (!group) {
                group = { provider: account.provider, first: groups.length, accounts: [] }
                groups.push(group)
            }
            group.accounts.push(account)
        }
        for (const group of groups) {
            const directRank = prefs.order.indexOf(group.provider)
            // Older AgentDeck preferences store account IDs instead of provider names.
            group.rank = directRank >= 0 ? directRank : group.accounts.reduce((rank, account) => {
                const index = prefs.order.indexOf(account.id)
                return index >= 0 ? Math.min(rank, index) : rank
            }, prefs.order.length)
        }
        groups.sort((a, b) => (a.rank - b.rank) || (a.first - b.first))
        const rows = []
        for (const group of groups) {
            if (prefs.hidden.indexOf(group.provider) >= 0)
                continue
            const visible = group.accounts.filter(account => account.status !== "disabled"
                && !(account.status === "error" && typeof account.error === "string"
                    && account.error.includes("is disabled in T3 settings.json")))
            for (const account of visible)
                rows.push(Object.assign({}, account, { providerSize: visible.length }))
        }
        return rows
    }

    function maskedEmail(email) {
        const at = email.indexOf("@")
        return at < 0 ? "•••" : (at === 0 ? "•" : String.fromCodePoint(email.codePointAt(0)))
            + "•••" + email.slice(at)
    }

    function toggleEmail(key) {
        const shown = root.revealedEmails
        root.revealedEmails = shown.indexOf(key) >= 0
            ? shown.filter(item => item !== key) : shown.concat(key)
    }

    function quotaGroups(account) {
        const windows = (account.windows || []).filter(window =>
            typeof window.remaining_percent === "number" && Number.isFinite(window.remaining_percent))
        const groups = []
        for (const window of windows) {
            const scope = window.scope || (account.provider === "antigravity"
                && String(window.key).startsWith("gemini-") ? "Gemini" : "")
            let group = groups.find(group => group.scope === scope)
            if (!group) {
                group = { scope: scope, windows: [] }
                groups.push(group)
            }
            group.windows.push(window)
        }
        for (const group of groups)
            group.windows.sort((a, b) => (a.duration_mins || Infinity) - (b.duration_mins || Infinity))
        return groups.sort((a, b) => Number(b.scope === "Gemini") - Number(a.scope === "Gemini"))
    }

    function periodLabel(window, scope) {
        switch (window.duration_mins) {
        case 300: return russian ? "5 ч" : qsTr("5 h")
        case 10080: return russian ? "Нед." : qsTr("Week")
        case 43200: return russian ? "Мес." : qsTr("Month")
        default: return scope && window.label.startsWith(scope + " · ")
            ? window.label.slice(scope.length + 3) : window.label
        }
    }

    // A passed reset on fresh data means the window has restarted; stale data may predate a moved reset.
    function effectiveRemaining(window, fresh) {
        if (fresh && window.resets_at && window.resets_at <= root.quotaNow)
            return 100
        return Math.max(0, Math.min(100, window.remaining_percent))
    }

    function samePeriod(a, b) {
        return a.key === b.key && a.duration_mins === b.duration_mins
    }

    // One ring per account and quota scope: the arc is the 5-hour window, the number is the
    // tightest longer window. Any exhausted window blocks the account until the latest of them resets.
    function quotaPool(account, windows) {
        const fresh = account.status === "ok" && !root.snapshotStale
        const readings = windows.map(window => ({ window: window, remaining: effectiveRemaining(window, fresh) }))
        const tightest = list => list.reduce((a, b) => b.remaining < a.remaining ? b : a, list[0])
        const short = readings.find(reading => reading.window.duration_mins === 300)
        const longer = readings.filter(reading => reading !== short)
        const blocker = readings.filter(reading => reading.remaining < 1)
            .reduce((a, b) => !a || (b.window.resets_at || 0) > (a.window.resets_at || 0) ? b : a, null)
        return {
            account: account, readings: readings,
            arc: short ? short.remaining : longer.length ? tightest(longer).remaining : 0,
            number: longer.length ? tightest(longer).remaining : short ? short.remaining : 0,
            blocker: blocker ? blocker.window : null
        }
    }

    function panelModel(rows) {
        const lines = []
        const credits = []
        let nextReset = Infinity
        for (const account of rows) {
            const owned = balances(account)
            for (const balance of owned)
                credits.push({ account: account, text: balanceText(balance),
                    name: account.providerSize > 1 ? accountLabel(account)
                        : providerLabels[account.provider] || account.provider })
            const groups = quotaGroups(account)
            // An account that failed before reporting anything still needs a visible ring.
            if (!groups.length && !owned.length)
                groups.push({ scope: "", windows: [] })
            for (const group of groups) {
                const key = account.provider + "\n" + group.scope
                let line = lines.find(line => line.key === key)
                if (!line) {
                    line = { key: key, provider: account.provider, scope: group.scope, pools: [], periods: [] }
                    lines.push(line)
                }
                line.pools.push(quotaPool(account, group.windows))
                for (const window of group.windows) {
                    if (!line.periods.some(period => samePeriod(period, window)))
                        line.periods.push(window)
                    if (account.status === "ok" && window.resets_at > root.quotaNow)
                        nextReset = Math.min(nextReset, window.resets_at)
                }
            }
        }
        for (const line of lines)
            line.periods.sort((a, b) => (a.duration_mins || Infinity) - (b.duration_mins || Infinity))
        return { lines: lines, credits: credits, nextReset: nextReset }
    }

    function scopeLabel(scope) {
        return scope === "Сторонние модели" ? (russian ? "сторонние" : qsTr("third-party")) : scope
    }

    function lineTitle(line, short) {
        const name = (short && lineLabels[line.provider]) || providerLabels[line.provider] || line.provider
        return line.scope ? name + " · " + scopeLabel(line.scope) : name
    }

    function accountLabel(account) {
        const email = typeof account.email === "string" ? account.email.trim() : ""
        const name = account.name || account.provider
        const label = providerLabels[account.provider] || account.provider
        if (account.providerSize === 1 && name.toLowerCase() === label.toLowerCase())
            return ""
        if (email && name.toLowerCase().includes(email.toLowerCase()))
            return label
        return name.includes("@") ? maskedEmail(name) : name
    }

    function ringText(pool) {
        if (!pool.readings.length)
            return pool.account.status === "ok" ? "—" : "!"
        if (!pool.blocker)
            return String(Math.round(pool.number))
        const seconds = (pool.blocker.resets_at || 0) - now
        return seconds > 0 ? shortDuration(seconds) : "0"
    }

    function poolTooltip(pool, scope) {
        const email = typeof pool.account.email === "string" ? pool.account.email.trim() : ""
        const parts = [accountLabel(pool.account) || (email ? maskedEmail(email) : lineTitle(
            { provider: pool.account.provider, scope: scope }, false))]
        for (const reading of pool.readings) {
            const reset = resetText(reading.window)
            parts.push(periodLabel(reading.window, scope) + ": " + Math.round(reading.remaining) + "%"
                + (reset ? (russian ? " · сброс через " : qsTr(" · resets in ")) + reset : ""))
        }
        const state = accountState(pool.account)
        if (state) {
            const detail = accountDetail(pool.account)
            parts.push(state + (detail ? " · " + detail : ""))
        }
        return parts.join("\n")
    }

    function shortDuration(seconds) {
        const [d, h, m] = russian ? ["д", "ч", "м"] : ["d", "h", "m"]
        return seconds >= 86400 ? Math.floor(seconds / 86400) + d
            : seconds >= 3600 ? Math.floor(seconds / 3600) + h : Math.max(1, Math.floor(seconds / 60)) + m
    }

    function duration(seconds) {
        const days = Math.floor(seconds / 86400)
        const hours = Math.floor(seconds % 86400 / 3600)
        const minutes = Math.max(1, Math.floor(seconds % 3600 / 60))
        const [d, h, m] = russian ? ["д", "ч", "м"] : ["d", "h", "m"]
        return days > 0 ? `${days}${d} ${hours}${h}` : hours > 0 ? `${hours}${h} ${minutes}${m}` : `${minutes}${m}`
    }

    function resetText(window) {
        const seconds = (window.resets_at || 0) - root.now
        return seconds > 0 ? duration(seconds) : ""
    }

    function resetTooltip(window) {
        if (!window.resets_at)
            return ""
        const at = Qt.formatDateTime(new Date(window.resets_at * 1000), "ddd d MMM, HH:mm")
        return (russian ? "Сброс: " : qsTr("Resets: ")) + at
    }

    function remainingColor(remaining) {
        return remaining <= 0 ? Kirigami.Theme.negativeTextColor
            : remaining <= 10 ? Kirigami.Theme.neutralTextColor : Kirigami.Theme.textColor
    }

    function balances(account) {
        return (account.balances || []).filter(balance =>
            balance.total !== null && balance.total !== undefined)
    }

    function balanceText(balance) {
        const amount = Number.parseFloat(balance.total)
        if (!Number.isFinite(amount))
            return String(balance.total)
        const text = amount.toLocaleString(Qt.locale(), "f", 2)
        return balance.currency === "USD" ? (russian ? text + " $" : "$" + text) : text + " " + balance.currency
    }

    function isStale(account) {
        return account.status === "stale"
            || (root.snapshotStale && (account.status === "ok" || account.status === "depleted"))
    }

    function accountState(account) {
        if (isStale(account))
            return russian ? "Данные устарели" : qsTr("Data is stale")
        if (account.status === "waiting")
            return russian ? "Ожидание данных" : qsTr("Waiting for data")
        if (account.status === "depleted")
            return russian ? "Баланс исчерпан" : qsTr("Balance depleted")
        if (account.status !== "ok")
            return russian ? "Ошибка обновления" : qsTr("Update failed")
        return ""
    }

    function accountDetail(account) {
        if (account.status !== "ok" && typeof account.error === "string" && account.error)
            return account.error
        if (!account.updated_at)
            return ""
        return (russian ? "обновлено " : qsTr("updated ")) + duration(Math.max(60, root.now - account.updated_at))
            + (russian ? " назад" : qsTr(" ago"))
    }

    function updateClock() {
        root.now = Date.now() / 1000
        // Countdown labels follow now; the ring model only needs the clock at a reset boundary.
        if (root.now >= root.panel.nextReset || root.now < root.quotaNow)
            root.quotaNow = root.now
    }

    onExpandedChanged: {
        root.revealedEmails = []
        root.openLine = ""
        root.openedAt = Date.now()
        if (root.expanded)
            quotaSource.connectSource(root.readCommand)
    }

    Timer {
        interval: 30000
        running: true
        repeat: true
        triggeredOnStart: true
        onTriggered: {
            root.updateClock()
            quotaSource.connectSource(root.readCommand)
        }
    }

    Plasma5Support.DataSource {
        id: quotaSource
        engine: "executable"

        onNewData: (source, result) => {
            disconnectSource(source)
            try {
                if (result["exit code"] !== 0)
                    throw new Error("read failed")
                const split = result.stdout.indexOf(root.preferenceSeparator)
                if (split < 0)
                    throw new Error("missing panel preferences separator")
                const snapshot = JSON.parse(result.stdout.slice(0, split))
                if (snapshot.schema_version !== 2 || !Array.isArray(snapshot.accounts))
                    throw new Error("unsupported snapshot")
                try {
                    const prefs = JSON.parse(result.stdout.slice(split + root.preferenceSeparator.length))
                    if (prefs && typeof prefs === "object" && !Array.isArray(prefs)
                        && (prefs.order === undefined || Array.isArray(prefs.order))
                        && (prefs.hidden === undefined || Array.isArray(prefs.hidden))) {
                        root.panelPreferences = {
                            order: prefs.order || [],
                            hidden: prefs.hidden || []
                        }
                    }
                } catch (error) {
                    // Keep the last good preferences if a refresh fails.
                }
                if (!root.panelPreferences && snapshot.accounts.length)
                    throw new Error("panel preferences unavailable")
                root.updateClock()
                root.snapshotUpdatedAt = Number.isFinite(snapshot.updated_at) ? snapshot.updated_at : 0
                const rows = snapshot.accounts.length ? root.panelRows(snapshot.accounts, root.panelPreferences) : []
                if (JSON.stringify(rows) !== JSON.stringify(root.accounts)) {
                    root.quotaNow = root.now
                    root.accounts = rows
                }
                root.stateMessage = root.accounts.length ? "" : (root.russian ? "Нет аккаунтов с данными о квотах" : qsTr("No accounts with quota data"))
            } catch (error) {
                root.accounts = []
                root.stateMessage = (root.russian ? "Квоты недоступны" : qsTr("Quota data unavailable"))
            }
        }
    }

    compactRepresentation: PlasmaComponents.ToolButton {
        Layout.fillHeight: true
        icon.name: "office-chart-bar-symbolic"
        text: (root.russian ? "Квоты ИИ" : qsTr("AI Usage"))
        display: PlasmaComponents.ToolButton.IconOnly
        onClicked: root.expanded = !root.expanded
    }

    fullRepresentation: ColumnLayout {
        id: popup
        readonly property real ringSize: Math.round(Kirigami.Units.gridUnit * 1.55)
        readonly property real countWidth: Kirigami.Units.gridUnit * 1.6
        readonly property real chevronSize: Kirigami.Units.iconSizes.small * 0.75
        readonly property real nameWidth: Math.min(Kirigami.Units.gridUnit * 9,
            Math.ceil(titleMetrics.advanceWidth) + chevronSize + 2 * Kirigami.Units.smallSpacing)
        readonly property int maxRings: root.panel.lines.reduce((most, line) => Math.max(most, line.pools.length), 1)
        // Line margins + name column + rings + count column, as laid out in the rows below.
        readonly property real fitWidth: Math.max(Kirigami.Units.gridUnit * 18, header.implicitWidth + 2 * root.inset,
            2 * root.inset + nameWidth + 2 * Kirigami.Units.largeSpacing + countWidth
                + maxRings * ringSize + (maxRings - 1) * Kirigami.Units.smallSpacing
                + Kirigami.Units.smallSpacing) // slack: fractional pixels must not push the last ring to a new line
        readonly property real fitHeight: Math.min(implicitHeight, Screen.desktopAvailableHeight * 0.8)
        // Plasma restores the last popup size; pinning min = max makes the popup follow the content.
        Layout.minimumWidth: fitWidth
        Layout.preferredWidth: fitWidth
        Layout.maximumWidth: fitWidth
        Layout.minimumHeight: fitHeight
        Layout.preferredHeight: fitHeight
        Layout.maximumHeight: fitHeight
        spacing: 0

        // One font size for every ring, small enough for the widest text ("100" or a reset like "59м")
        // to fit a chord of the inner circle; per-ring fitting made "100" smaller than "39".
        readonly property real ringStroke: Math.max(2, Math.round(ringSize / 12))
        readonly property real ringTextWidth: (ringSize - 2 * ringStroke) * 0.78
        readonly property int ringFontSize: Math.max(6, Math.floor(ringFontBase
            * Math.min(1, ringTextWidth / Math.max(1, wideNumber.advanceWidth, wideTime.advanceWidth))))
        readonly property int ringFontBase: Math.round(ringSize * 0.4)

        TextMetrics {
            id: wideNumber
            text: "100"
            font.pixelSize: popup.ringFontBase
            font.weight: Font.DemiBold
        }
        TextMetrics {
            id: wideTime
            text: root.russian ? "59м" : "59m"
            font.pixelSize: popup.ringFontBase
            font.weight: Font.DemiBold
        }

        TextMetrics {
            id: titleMetrics
            font: Kirigami.Theme.defaultFont
            text: root.panel.lines.map(line => root.lineTitle(line, true))
                .reduce((longest, title) => title.length > longest.length ? title : longest, "")
        }

        RowLayout {
            id: header
            Layout.fillWidth: true
            Layout.leftMargin: root.inset
            Layout.rightMargin: root.inset
            Layout.topMargin: Kirigami.Units.smallSpacing
            Layout.bottomMargin: Kirigami.Units.smallSpacing

            Kirigami.Heading {
                level: 3
                font.weight: Font.DemiBold
                text: root.toolTipMainText
                Layout.fillWidth: true
            }

            Kirigami.Icon {
                id: quotaHelpIcon
                visible: root.panel.lines.length > 0
                source: "question-symbolic"
                fallback: "help-contextual-symbolic"
                Layout.preferredWidth: Kirigami.Units.iconSizes.small
                Layout.preferredHeight: Kirigami.Units.iconSizes.small
                opacity: quotaHelpHover.hovered || activeFocus ? 1 : 0.6
                activeFocusOnTab: true
                Accessible.role: Accessible.StaticText
                Accessible.name: quotaHelp.text

                HoverHandler { id: quotaHelpHover }
                PlainToolTip {
                    id: quotaHelp
                    visible: quotaHelpHover.hovered || quotaHelpIcon.activeFocus
                    text: root.russian ? "Дуга — 5 ч. Число — меньший остаток за неделю или месяц."
                        : qsTr("Arc: 5 h. Number: lowest remaining weekly or monthly quota.")
                }
            }
        }

        PlasmaComponents.Label {
            visible: root.stateMessage.length > 0
            text: root.stateMessage
            Layout.fillWidth: true
            Layout.leftMargin: root.inset
            Layout.rightMargin: root.inset
            Layout.bottomMargin: Kirigami.Units.largeSpacing
            wrapMode: Text.Wrap
        }

        PlasmaComponents.ScrollView {
            id: scroll
            Layout.fillWidth: true
            Layout.fillHeight: true
            Layout.preferredHeight: body.implicitHeight
            contentWidth: availableWidth
            contentHeight: body.implicitHeight
            QQC2.ScrollBar.horizontal.policy: QQC2.ScrollBar.AlwaysOff
            // Only a screen-capped popup scrolls; otherwise the bar would flash while a row expands.
            QQC2.ScrollBar.vertical.policy: popup.implicitHeight > popup.fitHeight + 1
                ? QQC2.ScrollBar.AsNeeded : QQC2.ScrollBar.AlwaysOff

            ColumnLayout {
                id: body
                width: scroll.availableWidth
                spacing: 0

                // Measures "100%" with the exact font of the percent cells below.
                PlasmaComponents.Label {
                    id: percentProbe
                    visible: false
                    text: "100%"
                    font: Kirigami.Theme.smallFont
                    Component.onCompleted: font.weight = Font.DemiBold
                }

                Repeater {
                    model: root.panel.lines

                    ColumnLayout {
                        id: line
                        required property int index
                        required property var modelData
                        readonly property bool open: root.openLine === modelData.key
                        Layout.fillWidth: true
                        Layout.leftMargin: root.inset - Kirigami.Units.smallSpacing
                        Layout.rightMargin: root.inset - Kirigami.Units.smallSpacing
                        spacing: 0

                        Kirigami.Separator {
                            visible: line.index > 0 && !line.open
                                && root.openLine !== root.panel.lines[line.index - 1].key
                            Layout.fillWidth: true
                            Layout.leftMargin: Kirigami.Units.smallSpacing
                            Layout.rightMargin: Kirigami.Units.smallSpacing
                        }

                        QQC2.AbstractButton {
                            id: toggle
                            Layout.fillWidth: true
                            // The style's default padding would eat the width the rings were measured for.
                            leftPadding: 0
                            rightPadding: 0
                            topPadding: Kirigami.Units.smallSpacing
                            bottomPadding: Kirigami.Units.smallSpacing
                            Accessible.name: root.lineTitle(line.modelData, false)
                            Accessible.role: Accessible.Button
                            onClicked: root.openLine = line.open ? "" : line.modelData.key

                            background: Rectangle {
                                radius: Kirigami.Units.cornerRadius
                                color: Kirigami.Theme.highlightColor
                                opacity: line.open ? 0.14 : toggle.hovered ? 0.07 : 0
                                Behavior on opacity { NumberAnimation { duration: Kirigami.Units.shortDuration } }
                            }

                            contentItem: RowLayout {
                                id: lineRow
                                spacing: Kirigami.Units.largeSpacing

                                RowLayout {
                                    Layout.fillWidth: false
                                    Layout.preferredWidth: popup.nameWidth
                                    Layout.maximumWidth: popup.nameWidth
                                    Layout.leftMargin: Kirigami.Units.smallSpacing
                                    spacing: Kirigami.Units.smallSpacing

                                    Kirigami.Icon {
                                        source: "go-next-symbolic"
                                        Layout.preferredWidth: popup.chevronSize
                                        Layout.preferredHeight: popup.chevronSize
                                        opacity: 0.6
                                        rotation: line.open ? 90 : 0
                                        Behavior on rotation {
                                            NumberAnimation { duration: Kirigami.Units.longDuration; easing.type: Easing.InOutCubic }
                                        }
                                    }
                                    PlasmaComponents.Label {
                                        id: lineName
                                        Layout.fillWidth: true
                                        Layout.minimumWidth: 0
                                        text: root.lineTitle(line.modelData, true)
                                        textFormat: Text.PlainText
                                        elide: Text.ElideRight
                                    }
                                }

                                Flow {
                                    Layout.fillWidth: true
                                    Layout.minimumWidth: 0
                                    Layout.topMargin: Kirigami.Units.smallSpacing
                                    Layout.bottomMargin: Kirigami.Units.smallSpacing
                                    spacing: Kirigami.Units.smallSpacing

                                    Repeater {
                                        model: line.modelData.pools

                                        Item {
                                            id: ring
                                            required property var modelData
                                            readonly property real size: popup.ringSize
                                            readonly property real stroke: popup.ringStroke
                                            readonly property bool blocked: modelData.blocker !== null
                                                || (!modelData.readings.length && modelData.account.status !== "ok")
                                            readonly property color arcColor: blocked ? Kirigami.Theme.negativeTextColor
                                                : modelData.arc <= 10 ? Kirigami.Theme.neutralTextColor
                                                : Kirigami.Theme.highlightColor
                                            // Rings sweep in when the popup opens; later data refreshes rebuild them in place.
                                            property real shownArc: 0
                                            readonly property real targetArc: blocked ? 100 : modelData.arc
                                            Behavior on shownArc {
                                                id: sweep
                                                enabled: false
                                                NumberAnimation { duration: Kirigami.Units.veryLongDuration; easing.type: Easing.OutCubic }
                                            }
                                            Component.onCompleted: {
                                                sweep.enabled = Date.now() - root.openedAt <= 1500
                                                shownArc = Qt.binding(() => ring.targetArc)
                                            }
                                            implicitWidth: size
                                            implicitHeight: size
                                            opacity: root.isStale(modelData.account) ? 0.5 : 1

                                            Shape {
                                                anchors.fill: parent
                                                preferredRendererType: Shape.CurveRenderer

                                                ShapePath {
                                                    strokeColor: Qt.alpha(Kirigami.Theme.textColor, 0.15)
                                                    strokeWidth: ring.stroke
                                                    fillColor: "transparent"
                                                    PathAngleArc {
                                                        centerX: ring.size / 2; centerY: ring.size / 2
                                                        radiusX: (ring.size - ring.stroke) / 2; radiusY: radiusX
                                                        startAngle: -90; sweepAngle: 360
                                                    }
                                                }
                                                ShapePath {
                                                    strokeColor: ring.arcColor
                                                    strokeWidth: ring.stroke
                                                    fillColor: "transparent"
                                                    capStyle: ShapePath.FlatCap
                                                    PathAngleArc {
                                                        centerX: ring.size / 2; centerY: ring.size / 2
                                                        radiusX: (ring.size - ring.stroke) / 2; radiusY: radiusX
                                                        startAngle: -90
                                                        sweepAngle: 3.6 * ring.shownArc
                                                    }
                                                }
                                            }

                                            PlasmaComponents.Label {
                                                anchors.fill: parent
                                                horizontalAlignment: Text.AlignHCenter
                                                verticalAlignment: Text.AlignVCenter
                                                text: root.ringText(ring.modelData)
                                                font.pixelSize: popup.ringFontSize
                                                font.weight: Font.DemiBold
                                                font.features: { "tnum": 1 }
                                                color: ring.blocked ? Kirigami.Theme.negativeTextColor
                                                    : root.remainingColor(ring.modelData.number)
                                            }

                                            Accessible.role: Accessible.StaticText
                                            Accessible.name: root.poolTooltip(ring.modelData, line.modelData.scope)
                                            HoverHandler { id: ringHover }
                                            PlainToolTip {
                                                visible: ringHover.hovered
                                                text: ring.Accessible.name
                                            }
                                        }
                                    }
                                }

                                PlasmaComponents.Label {
                                    Layout.preferredWidth: popup.countWidth
                                    Layout.rightMargin: Kirigami.Units.smallSpacing
                                    horizontalAlignment: Text.AlignRight
                                    text: line.modelData.pools.filter(pool => pool.readings.length && !pool.blocker).length
                                        + "/" + line.modelData.pools.length
                                    font.weight: Font.DemiBold
                                    font.features: { "tnum": 1 }
                                }
                            }
                        }

                        Item {
                            id: detailsClip
                            Layout.fillWidth: true
                            // Height changes at once: animating it resized the popup window every frame.
                            // Only opacity and offset animate, which costs no relayout.
                            Layout.preferredHeight: details.implicitHeight + Kirigami.Units.largeSpacing
                            visible: line.open

                            ColumnLayout {
                                id: details
                                x: Kirigami.Units.smallSpacing
                                width: parent.width - 2 * Kirigami.Units.smallSpacing
                                opacity: line.open ? 1 : 0
                                Behavior on opacity { NumberAnimation { duration: Kirigami.Units.longDuration } }
                                transform: Translate {
                                    y: line.open ? 0 : -Kirigami.Units.largeSpacing
                                    Behavior on y {
                                        NumberAnimation { duration: Kirigami.Units.longDuration; easing.type: Easing.OutCubic }
                                    }
                                }
                                spacing: Kirigami.Units.smallSpacing / 2

                                RowLayout {
                                    Layout.fillWidth: true
                                    spacing: Kirigami.Units.largeSpacing
                                    Item { Layout.preferredWidth: popup.nameWidth }
                                    Repeater {
                                        model: line.modelData.periods
                                        PlasmaComponents.Label {
                                            required property var modelData
                                            Layout.fillWidth: true
                                            Layout.preferredWidth: 1
                                            text: root.periodLabel(modelData, line.modelData.scope)
                                            textFormat: Text.PlainText
                                            font: Kirigami.Theme.smallFont
                                            opacity: 0.7
                                        }
                                    }
                                }

                                Repeater {
                                    model: line.open ? line.modelData.pools : []

                                    ColumnLayout {
                                        id: detail
                                        required property int index
                                        required property var modelData
                                        readonly property string email: typeof modelData.account.email === "string"
                                            ? modelData.account.email.trim() : ""
                                        readonly property string emailKey: JSON.stringify([modelData.account.id, email])
                                        readonly property bool emailRevealed: email.length > 0
                                            && root.revealedEmails.indexOf(emailKey) >= 0
                                        readonly property string stateText: root.accountState(modelData.account)
                                        Layout.fillWidth: true
                                        spacing: 0

                                        RowLayout {
                                            Layout.fillWidth: true
                                            spacing: Kirigami.Units.largeSpacing

                                            // Matches the ring row: the number sits under the line name, cells under the rings.
                                            RowLayout {
                                                readonly property real indent: Kirigami.Units.iconSizes.small * 0.75
                                                    + Kirigami.Units.smallSpacing
                                                Layout.fillWidth: false
                                                Layout.leftMargin: indent
                                                Layout.preferredWidth: popup.nameWidth - indent
                                                Layout.maximumWidth: popup.nameWidth - indent
                                                spacing: Kirigami.Units.smallSpacing

                                                // Same order as the rings above; the full name is in the tooltip.
                                                PlasmaComponents.Label {
                                                    id: detailName
                                                    visible: line.modelData.pools.length > 1
                                                    text: "#" + (detail.index + 1)
                                                    font: Kirigami.Theme.smallFont
                                                    HoverHandler { id: nameHover }
                                                    PlainToolTip {
                                                        visible: nameHover.hovered && text.length > 0
                                                        text: root.accountLabel(detail.modelData.account)
                                                    }
                                                }

                                                // A plain label, not a ToolButton: button padding pushed it off the row's text line.
                                                PlasmaComponents.Label {
                                                    id: emailLabel
                                                    visible: detail.email.length > 0
                                                    Layout.fillWidth: true
                                                    Layout.minimumWidth: 0
                                                    text: detail.emailRevealed ? detail.email : root.maskedEmail(detail.email)
                                                    textFormat: Text.PlainText
                                                    font: Kirigami.Theme.smallFont
                                                    opacity: emailHover.hovered || activeFocus ? 1 : 0.7
                                                    elide: Text.ElideRight
                                                    activeFocusOnTab: true
                                                    readonly property string actionLabel: detail.emailRevealed
                                                        ? (root.russian ? "Скрыть адрес почты" : qsTr("Hide email address"))
                                                        : (root.russian ? "Показать адрес почты" : qsTr("Show email address"))
                                                    Accessible.role: Accessible.Button
                                                    Accessible.name: actionLabel + ": " + text
                                                    Accessible.onPressAction: root.toggleEmail(detail.emailKey)
                                                    Keys.onSpacePressed: root.toggleEmail(detail.emailKey)
                                                    Keys.onReturnPressed: root.toggleEmail(detail.emailKey)
                                                    TapHandler { onTapped: root.toggleEmail(detail.emailKey) }
                                                    HoverHandler { id: emailHover; cursorShape: Qt.PointingHandCursor }
                                                    PlainToolTip {
                                                        visible: emailHover.hovered
                                                        text: detail.emailRevealed && emailLabel.truncated
                                                            ? detail.email : emailLabel.actionLabel
                                                    }
                                                }
                                            }

                                            Repeater {
                                                model: line.modelData.periods

                                                RowLayout {
                                                    id: cell
                                                    required property var modelData
                                                    readonly property var reading: detail.modelData.readings.find(reading =>
                                                        root.samePeriod(reading.window, modelData)) || null
                                                    Layout.fillWidth: true
                                                    Layout.preferredWidth: 1
                                                    Layout.minimumWidth: 0
                                                    spacing: Kirigami.Units.smallSpacing

                                                    PlasmaComponents.Label {
                                                        // Fixed width so reset times start at one x for 0%…100%.
                                                        Layout.preferredWidth: Math.max(implicitWidth, percentProbe.implicitWidth)
                                                        text: cell.reading ? Math.round(cell.reading.remaining) + "%" : "—"
                                                        // One font size across the row keeps every label on the same text line.
                                                        font: Kirigami.Theme.smallFont
                                                        // font.weight next to font: is a QML error; set it once the font is copied.
                                                        Component.onCompleted: font.weight = Font.DemiBold
                                                        color: cell.reading ? root.remainingColor(cell.reading.remaining)
                                                            : Kirigami.Theme.disabledTextColor
                                                    }
                                                    PlasmaComponents.Label {
                                                        Layout.fillWidth: true
                                                        Layout.minimumWidth: 0
                                                        text: cell.reading ? root.resetText(cell.reading.window) : ""
                                                        font: Kirigami.Theme.smallFont
                                                        opacity: 0.7
                                                        elide: Text.ElideRight
                                                    }

                                                    HoverHandler { id: cellHover }
                                                    PlasmaComponents.ToolTip {
                                                        visible: cellHover.hovered && text.length > 0
                                                        text: cell.reading ? root.resetTooltip(cell.reading.window) : ""
                                                    }
                                                }
                                            }
                                        }

                                        PlasmaComponents.Label {
                                            visible: detail.stateText.length > 0
                                            Layout.fillWidth: true
                                            readonly property string more: root.accountDetail(detail.modelData.account)
                                            text: detail.stateText + (more ? " · " + more : "")
                                            textFormat: Text.PlainText
                                            font: Kirigami.Theme.smallFont
                                            color: root.isStale(detail.modelData.account)
                                                ? Kirigami.Theme.neutralTextColor : Kirigami.Theme.negativeTextColor
                                            wrapMode: Text.Wrap
                                            maximumLineCount: 2
                                            elide: Text.ElideRight
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                Kirigami.Separator {
                    visible: root.panel.lines.length > 0 && root.panel.credits.length > 0
                        && root.openLine !== root.panel.lines[root.panel.lines.length - 1].key
                    Layout.fillWidth: true
                    Layout.leftMargin: root.inset
                    Layout.rightMargin: root.inset
                }

                Flow {
                    visible: root.panel.credits.length > 0
                    Layout.fillWidth: true
                    Layout.leftMargin: root.inset
                    Layout.rightMargin: root.inset
                    Layout.topMargin: Kirigami.Units.smallSpacing * 2
                    Layout.bottomMargin: Kirigami.Units.largeSpacing
                    spacing: Kirigami.Units.gridUnit

                    Repeater {
                        model: root.panel.credits

                        RowLayout {
                            id: credit
                            required property var modelData
                            readonly property string stateText: root.accountState(modelData.account)
                            spacing: Kirigami.Units.smallSpacing

                            PlasmaComponents.Label {
                                text: credit.modelData.name
                                textFormat: Text.PlainText
                            }
                            PlasmaComponents.Label {
                                text: credit.modelData.text
                                textFormat: Text.PlainText
                                font.weight: Font.DemiBold
                                font.features: { "tnum": 1 }
                                color: credit.stateText ? Kirigami.Theme.neutralTextColor : Kirigami.Theme.textColor
                            }

                            HoverHandler { id: creditHover }
                            PlasmaComponents.ToolTip {
                                visible: creditHover.hovered && credit.stateText.length > 0
                                text: credit.stateText
                            }
                        }
                    }
                }

                Item {
                    visible: root.panel.credits.length === 0
                    implicitHeight: Kirigami.Units.largeSpacing
                }
            }
        }
    }
}
