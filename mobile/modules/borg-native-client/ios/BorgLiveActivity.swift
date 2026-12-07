// BorgLiveActivity.swift - ActivityKit Live Activity + Dynamic Island for the active agent session.
//
// The app target drives it through BorgLiveActivityBridge (called from BorgNativeClientModule.mm with
// the session's turn state, subagent count and pending approvals as the JS store sees them); the
// widget extension adds BorgSessionLiveActivity to its WidgetBundle. Both link the
// BorgNativeClient/LiveActivity subspec so they share BorgSessionActivityAttributes.
import Foundation

#if canImport(ActivityKit)
import ActivityKit
import SwiftUI
import WidgetKit

@available(iOS 16.1, *)
public struct BorgSessionActivityAttributes: ActivityAttributes {
    public struct ContentState: Codable, Hashable {
        /// BorgTurnState (0 idle, 1 queued, 2 running, 3 awaiting approval, 4 awaiting input,
        /// 5 cancelling, 6 completed, 7 failed, 8 cancelled).
        public var turnState: Int
        public var subagents: Int
        public var pendingApprovals: Int
        public var updatedAt: Date

        public init(turnState: Int, subagents: Int, pendingApprovals: Int, updatedAt: Date = Date()) {
            self.turnState = turnState
            self.subagents = subagents
            self.pendingApprovals = pendingApprovals
            self.updatedAt = updatedAt
        }

        public var label: String {
            switch turnState {
            case 1: return "Queued"
            case 2: return "Running"
            case 3: return "Needs approval"
            case 4: return "Needs input"
            case 5: return "Cancelling"
            case 6: return "Done"
            case 7: return "Failed"
            case 8: return "Cancelled"
            default: return "Idle"
            }
        }

        public var symbol: String {
            switch turnState {
            case 2: return "bolt.fill"
            case 3, 4: return "exclamationmark.bubble.fill"
            case 6: return "checkmark.circle.fill"
            case 7: return "xmark.octagon.fill"
            default: return "circle.dashed"
            }
        }

        public var finished: Bool { turnState >= 6 }
    }

    public var sessionIdHex: String
    public var title: String

    public init(sessionIdHex: String, title: String) {
        self.sessionIdHex = sessionIdHex
        self.title = title
    }
}

/// Starts, updates and ends one Live Activity per session id.
@available(iOS 16.2, *)
public final class BorgLiveActivityController {
    public static let shared = BorgLiveActivityController()
    private let lock = NSLock()

    private func activity(for sessionIdHex: String) -> Activity<BorgSessionActivityAttributes>? {
        Activity<BorgSessionActivityAttributes>.activities.first { $0.attributes.sessionIdHex == sessionIdHex }
    }

    public func update(sessionIdHex: String, title: String, state: BorgSessionActivityAttributes.ContentState) {
        lock.lock()
        defer { lock.unlock() }
        // Approvals are time-critical: alert-worthy relevance outranks a plain progress update.
        let content = ActivityContent(state: state, staleDate: Date().addingTimeInterval(15 * 60),
                                      relevanceScore: state.pendingApprovals > 0 ? 100 : 50)
        if let current = activity(for: sessionIdHex) {
            Task {
                if state.finished {
                    await current.end(content, dismissalPolicy: .after(Date().addingTimeInterval(10 * 60)))
                } else {
                    await current.update(content)
                }
            }
            return
        }
        guard !state.finished, ActivityAuthorizationInfo().areActivitiesEnabled else { return }
        _ = try? Activity.request(attributes: BorgSessionActivityAttributes(sessionIdHex: sessionIdHex, title: title),
                                  content: content, pushType: nil)
    }

    public func end(sessionIdHex: String) {
        lock.lock()
        defer { lock.unlock() }
        guard let current = activity(for: sessionIdHex) else { return }
        Task { await current.end(nil, dismissalPolicy: .immediate) }
    }
}

/// Objective-C entry points for BorgNativeClientModule.mm.
@objc(BorgLiveActivityBridge)
public final class BorgLiveActivityBridge: NSObject {
    @objc public static func update(sessionIdHex: String, title: String, turnState: Int, subagents: Int,
                                    pendingApprovals: Int) {
        guard #available(iOS 16.2, *) else { return }
        BorgLiveActivityController.shared.update(
            sessionIdHex: sessionIdHex, title: title,
            state: .init(turnState: turnState, subagents: subagents, pendingApprovals: pendingApprovals))
    }

    @objc public static func end(sessionIdHex: String) {
        guard #available(iOS 16.2, *) else { return }
        BorgLiveActivityController.shared.end(sessionIdHex: sessionIdHex)
    }
}

// MARK: - Widget extension UI

@available(iOS 16.2, *)
public struct BorgSessionLiveActivity: Widget {
    public init() {}

    public var body: some WidgetConfiguration {
        ActivityConfiguration(for: BorgSessionActivityAttributes.self) { context in
            HStack(spacing: 12) {
                Image(systemName: context.state.symbol).font(.title2)
                VStack(alignment: .leading, spacing: 2) {
                    Text(context.attributes.title).font(.headline).lineLimit(1)
                    Text(context.state.label).font(.subheadline).foregroundStyle(.secondary)
                }
                Spacer()
                BorgCounters(state: context.state)
            }
            .padding()
            .widgetURL(URL(string: "borg://session/\(context.attributes.sessionIdHex)"))
        } dynamicIsland: { context in
            DynamicIsland {
                DynamicIslandExpandedRegion(.leading) {
                    Label(context.state.label, systemImage: context.state.symbol).font(.caption)
                }
                DynamicIslandExpandedRegion(.trailing) {
                    BorgCounters(state: context.state)
                }
                DynamicIslandExpandedRegion(.bottom) {
                    Text(context.attributes.title).font(.footnote).lineLimit(1)
                }
            } compactLeading: {
                Image(systemName: context.state.symbol)
            } compactTrailing: {
                if context.state.pendingApprovals > 0 {
                    Text("\(context.state.pendingApprovals)").foregroundStyle(.orange).bold()
                } else {
                    Text("\(context.state.subagents)")
                }
            } minimal: {
                Image(systemName: context.state.pendingApprovals > 0 ? "exclamationmark.circle.fill"
                                                                     : context.state.symbol)
            }
            .widgetURL(URL(string: "borg://session/\(context.attributes.sessionIdHex)"))
            .keylineTint(context.state.pendingApprovals > 0 ? .orange : .accentColor)
        }
    }
}

@available(iOS 16.2, *)
struct BorgCounters: View {
    let state: BorgSessionActivityAttributes.ContentState

    var body: some View {
        HStack(spacing: 8) {
            Label("\(state.subagents)", systemImage: "person.2.fill").font(.caption)
            if state.pendingApprovals > 0 {
                Label("\(state.pendingApprovals)", systemImage: "hand.raised.fill")
                    .font(.caption.bold())
                    .foregroundStyle(.orange)
            }
        }
    }
}
#endif
