import QtCore
import QtQuick
import QtQuick.Controls as QQC2
import QtQuick.Layouts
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
    property real now: Date.now() / 1000
    property string stateMessage: (root.russian ? "Загрузка квот…" : qsTr("Reading quota data…"))
    readonly property string snapshot: decodeURIComponent(
        String(StandardPaths.writableLocation(StandardPaths.GenericStateLocation)).replace(/^file:\/\//, ""))
        + "/agentdeck/usage/state.json"
    property var panelPreferences: ({ order: [], hidden: [] })
    readonly property string preferenceSeparator: "\n=== agentdeck panel preferences ===\n"
    readonly property string readCommand: "sh -c 'cat -- \"$1\" || exit; printf \"\\n=== agentdeck panel preferences ===\\n\";"
        + " cat -- \"${AGENTDECK_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/agentdeck}/ai-usage-visibility.json\""
        + " 2>/dev/null || printf \"{}\"' sh " + "'" + snapshot.replace(/'/g, "'\\''") + "'"
    readonly property var providerLabels: ({
        codex: "Codex", claude: "Claude", antigravity: "Antigravity", "opencode-go": "OpenCode Go",
        openrouter: "OpenRouter", vercel: "Vercel"
    })
    toolTipMainText: (root.russian ? "Квоты ИИ" : qsTr("AI Usage"))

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
            visible.forEach((account, index) => {
                rows.push(Object.assign({}, account, {
                    providerHeading: index === 0 ? group.provider : "", providerSize: visible.length
                }))
            })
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
        if (fresh && window.resets_at && window.resets_at <= root.now)
            return 100
        return Math.max(0, Math.min(100, window.remaining_percent))
    }

    // An exhausted week blocks the 5-hour window of the same scope until the week resets.
    function blockingWeek(window, windows, fresh) {
        return window.duration_mins !== 300 ? null
            : windows.find(other => other.duration_mins === 10080 && effectiveRemaining(other, fresh) < 1) || null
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

    function accountState(account) {
        if (account.status === "stale")
            return russian ? "Данные устарели" : qsTr("Data is stale")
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

    onExpandedChanged: {
        root.revealedEmails = []
        if (root.expanded)
            quotaSource.connectSource(root.readCommand)
    }

    Timer {
        interval: 30000
        running: true
        repeat: true
        triggeredOnStart: true
        onTriggered: {
            root.now = Date.now() / 1000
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
                    if (prefs && typeof prefs === "object" && !Array.isArray(prefs)) {
                        root.panelPreferences = {
                            order: Array.isArray(prefs.order) ? prefs.order : [],
                            hidden: Array.isArray(prefs.hidden) ? prefs.hidden : []
                        }
                    }
                } catch (error) {
                    // AgentDeck may be writing new settings; keep the last good preferences.
                }
                root.now = Date.now() / 1000
                root.accounts = root.panelRows(snapshot.accounts, root.panelPreferences)
                root.stateMessage = root.accounts.length ? "" : (root.russian ? "Нет аккаунтов с данными о квотах" : qsTr("No accounts with quota data"))
            } catch (error) {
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
        Layout.minimumWidth: Kirigami.Units.gridUnit * 15
        Layout.preferredWidth: Kirigami.Units.gridUnit * 24
        Layout.minimumHeight: Kirigami.Units.gridUnit * 12
        Layout.preferredHeight: Kirigami.Units.gridUnit * 25
        spacing: Kirigami.Units.smallSpacing

        RowLayout {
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

            PlasmaComponents.Label {
                visible: root.accounts.length > 0
                text: root.russian ? "Остаток" : qsTr("Remaining")
                color: Kirigami.Theme.textColor
            }
        }

        PlasmaComponents.Label {
            visible: root.stateMessage.length > 0
            text: root.stateMessage
            Layout.fillWidth: true
            Layout.leftMargin: root.inset
            Layout.rightMargin: root.inset
            wrapMode: Text.Wrap
        }

        PlasmaComponents.ScrollView {
            Layout.fillWidth: true
            Layout.fillHeight: true
            contentWidth: availableWidth
            QQC2.ScrollBar.horizontal.policy: QQC2.ScrollBar.AlwaysOff

            ListView {
                clip: true
                bottomMargin: Kirigami.Units.largeSpacing
                model: root.accounts
                delegate: ColumnLayout {
                    id: account
                    required property int index
                    required property var modelData
                    readonly property var groups: root.quotaGroups(modelData)
                    readonly property var credits: root.balances(modelData)
                    readonly property string stateText: root.accountState(modelData)
                    readonly property string email: typeof modelData.email === "string" ? modelData.email.trim() : ""
                    readonly property string emailKey: JSON.stringify([modelData.id, email])
                    readonly property bool emailRevealed: email.length > 0 && root.revealedEmails.indexOf(emailKey) >= 0
                    readonly property bool fresh: modelData.status === "ok"
                    readonly property string displayName: {
                        const name = modelData.name || modelData.provider
                        const label = root.providerLabels[modelData.provider] || modelData.provider
                        if (modelData.providerSize === 1 && name.toLowerCase() === label.toLowerCase())
                            return ""
                        return email && name.toLowerCase().includes(email.toLowerCase()) ? label : name
                    }
                    width: ListView.view.width
                    spacing: Kirigami.Units.smallSpacing

                    RowLayout {
                        visible: account.modelData.providerHeading.length > 0
                        Layout.fillWidth: true
                        Layout.leftMargin: root.inset
                        Layout.rightMargin: root.inset
                        Layout.topMargin: account.index === 0 ? Kirigami.Units.smallSpacing : Kirigami.Units.largeSpacing
                        spacing: Kirigami.Units.largeSpacing

                        Kirigami.Heading {
                            level: 4
                            font.weight: Font.Bold
                            text: root.providerLabels[account.modelData.providerHeading] || account.modelData.providerHeading
                            textFormat: Text.PlainText
                        }

                        Rectangle {
                            Layout.fillWidth: true
                            implicitHeight: 1
                            color: Kirigami.Theme.textColor
                            opacity: 0.25
                        }
                    }

                    Rectangle {
                        visible: account.index > 0 && !account.modelData.providerHeading
                        Layout.fillWidth: true
                        Layout.leftMargin: root.inset
                        Layout.rightMargin: root.inset
                        implicitHeight: 1
                        Layout.topMargin: Kirigami.Units.smallSpacing
                        color: Kirigami.Theme.textColor
                        opacity: 0.17
                    }

                    RowLayout {
                        visible: account.displayName.length > 0 || account.email.length > 0
                        Layout.fillWidth: true
                        Layout.leftMargin: root.inset
                        Layout.rightMargin: root.inset
                        Layout.topMargin: account.modelData.providerHeading ? 0 : Kirigami.Units.smallSpacing

                        PlasmaComponents.Label {
                            id: accountName
                            Layout.fillWidth: true
                            Layout.minimumWidth: 0
                            text: account.displayName
                            textFormat: Text.PlainText
                            font: Kirigami.Theme.smallFont
                            elide: Text.ElideRight
                            HoverHandler { id: accountHover }
                            PlasmaComponents.ToolTip {
                                visible: accountHover.hovered && accountName.truncated
                                text: accountName.text
                            }
                        }

                        PlasmaComponents.ToolButton {
                            id: emailButton
                            visible: account.email.length > 0
                            Layout.minimumWidth: 0
                            Layout.preferredWidth: Math.min(implicitWidth, (account.width - 2 * root.inset)
                                * (account.emailRevealed ? 0.67 : 0.55))
                            Layout.preferredHeight: Kirigami.Units.iconSizes.smallMedium
                            padding: 0
                            text: !account.email ? "" : account.emailRevealed ? account.email
                                : root.maskedEmail(account.email)
                            readonly property string actionLabel: account.emailRevealed
                                ? (root.russian ? "Скрыть адрес почты" : qsTr("Hide email address"))
                                : (root.russian ? "Показать адрес почты" : qsTr("Show email address"))
                            Accessible.name: actionLabel + ": " + text
                            onClicked: root.toggleEmail(account.emailKey)

                            contentItem: RowLayout {
                                spacing: Kirigami.Units.smallSpacing
                                Kirigami.Icon {
                                    source: account.emailRevealed ? "view-hidden-symbolic" : "view-visible-symbolic"
                                    Layout.preferredWidth: Kirigami.Units.iconSizes.small
                                    Layout.preferredHeight: Kirigami.Units.iconSizes.small
                                }
                                PlasmaComponents.Label {
                                    id: emailLabel
                                    Layout.fillWidth: true
                                    Layout.minimumWidth: 0
                                    text: emailButton.text
                                    textFormat: Text.PlainText
                                    font: Kirigami.Theme.smallFont
                                    elide: Text.ElideRight
                                }
                            }

                            PlasmaComponents.ToolTip {
                                visible: emailButton.hovered
                                text: account.emailRevealed && emailLabel.truncated
                                    ? account.email : emailButton.actionLabel
                            }
                        }

                    }

                    PlasmaComponents.Label {
                        id: accountStatus
                        visible: account.stateText.length > 0
                        Layout.fillWidth: true
                        Layout.leftMargin: root.inset
                        Layout.rightMargin: root.inset
                        readonly property string detail: root.accountDetail(account.modelData)
                        text: account.stateText + (detail ? " · " + detail : "")
                        textFormat: Text.PlainText
                        font: Kirigami.Theme.smallFont
                        color: account.modelData.status === "stale" ? Kirigami.Theme.neutralTextColor
                            : Kirigami.Theme.negativeTextColor
                        wrapMode: Text.Wrap
                        maximumLineCount: 2
                        elide: Text.ElideRight
                        HoverHandler { id: statusHover }
                        PlasmaComponents.ToolTip {
                            visible: statusHover.hovered && accountStatus.truncated
                            text: accountStatus.text
                        }
                    }

                    Repeater {
                        model: account.groups

                        RowLayout {
                            id: quotaGroup
                            required property var modelData
                            Layout.fillWidth: true
                            Layout.leftMargin: root.inset
                            Layout.rightMargin: root.inset
                            spacing: Kirigami.Units.largeSpacing

                            PlasmaComponents.Label {
                                visible: quotaGroup.modelData.scope.length > 0
                                Layout.preferredWidth: Kirigami.Units.gridUnit * 5
                                Layout.minimumWidth: 0
                                Layout.alignment: Qt.AlignTop
                                text: quotaGroup.modelData.scope === "Сторонние модели"
                                    ? (root.russian ? "Сторонние" : qsTr("Third-party"))
                                    : quotaGroup.modelData.scope
                                Accessible.name: quotaGroup.modelData.scope
                                textFormat: Text.PlainText
                                elide: Text.ElideRight
                            }

                            GridLayout {
                                Layout.fillWidth: true
                                Layout.minimumWidth: 0
                                columns: Math.max(1, Math.min(quotaGroup.modelData.windows.length,
                                    3, Math.floor(width / (Kirigami.Units.gridUnit * 3.5))))
                                columnSpacing: Kirigami.Units.largeSpacing
                                rowSpacing: Kirigami.Units.smallSpacing

                                Repeater {
                                    model: quotaGroup.modelData.windows

                                    ColumnLayout {
                                        id: period
                                        required property var modelData
                                        readonly property var blocker: root.blockingWeek(modelData,
                                            quotaGroup.modelData.windows, account.fresh)
                                        readonly property real remaining: blocker ? 0
                                            : root.effectiveRemaining(modelData, account.fresh)
                                        readonly property string reset: remaining < 100
                                            ? root.resetText(blocker || modelData) : ""
                                        Layout.fillWidth: true
                                        Layout.preferredWidth: 1
                                        Layout.minimumWidth: 0
                                        Layout.alignment: Qt.AlignTop
                                        spacing: 0

                                        RowLayout {
                                            Layout.fillWidth: true
                                            PlasmaComponents.Label {
                                                Layout.fillWidth: true
                                                Layout.minimumWidth: 0
                                                text: root.periodLabel(period.modelData, quotaGroup.modelData.scope)
                                                textFormat: Text.PlainText
                                                elide: Text.ElideRight
                                            }

                                            PlasmaComponents.Label {
                                                text: qsTr("%1%").arg(Math.round(period.remaining))
                                                font.weight: Font.DemiBold
                                                font.features: { "tnum": 1 }
                                                color: root.remainingColor(period.remaining)
                                            }
                                        }

                                        PlasmaComponents.ProgressBar {
                                            Layout.fillWidth: true
                                            Layout.preferredHeight: Kirigami.Units.smallSpacing
                                            padding: 0
                                            Accessible.name: period.modelData.label
                                            Accessible.description: period.reset
                                            from: 0
                                            to: 100
                                            value: period.remaining

                                            background: Rectangle {
                                                radius: height / 2
                                                color: Kirigami.Theme.textColor
                                                opacity: 0.15
                                            }

                                            contentItem: Item {
                                                Rectangle {
                                                    width: parent.width * period.remaining / 100
                                                    height: parent.height
                                                    radius: height / 2
                                                    color: period.remaining <= 10 ? Kirigami.Theme.neutralTextColor
                                                        : Kirigami.Theme.highlightColor
                                                }
                                            }
                                        }

                                        RowLayout {
                                            visible: period.reset.length > 0
                                            Layout.fillWidth: true
                                            Layout.topMargin: Kirigami.Units.smallSpacing / 2
                                            spacing: Kirigami.Units.smallSpacing / 2
                                            opacity: 0.75

                                            Kirigami.Icon {
                                                source: "view-refresh-symbolic"
                                                Layout.preferredWidth: Kirigami.Units.iconSizes.small * 0.75
                                                Layout.preferredHeight: Kirigami.Units.iconSizes.small * 0.75
                                            }
                                            PlasmaComponents.Label {
                                                Layout.fillWidth: true
                                                Layout.minimumWidth: 0
                                                text: period.reset
                                                font: Kirigami.Theme.smallFont
                                                elide: Text.ElideRight
                                            }
                                        }

                                        HoverHandler { id: periodHover }
                                        PlasmaComponents.ToolTip {
                                            visible: periodHover.hovered && text.length > 0
                                            text: root.resetTooltip(period.blocker || period.modelData)
                                        }
                                    }
                                }
                            }
                        }
                    }

                    Repeater {
                        model: account.credits

                        RowLayout {
                            required property var modelData
                            Layout.fillWidth: true
                            Layout.leftMargin: root.inset
                            Layout.rightMargin: root.inset

                            PlasmaComponents.Label {
                                Layout.fillWidth: true
                                text: root.russian ? "Баланс" : qsTr("Balance")
                            }
                            PlasmaComponents.Label {
                                text: root.balanceText(modelData)
                                textFormat: Text.PlainText
                                font.weight: Font.DemiBold
                                font.features: { "tnum": 1 }
                            }
                        }
                    }

                    PlasmaComponents.Label {
                        visible: account.groups.length === 0 && account.credits.length === 0 && !account.stateText
                        Layout.fillWidth: true
                        Layout.leftMargin: root.inset
                        Layout.rightMargin: root.inset
                        text: root.russian ? "Нет данных о квотах" : qsTr("No quota data")
                        wrapMode: Text.Wrap
                    }
                }
            }
        }
    }
}
