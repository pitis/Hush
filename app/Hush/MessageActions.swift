import Foundation

/// What can be done to a message, after Signal Desktop: react, edit and delete for everyone.
enum MessageActions {
    /// Signal's default reactions.
    static let quickReactions = ["❤️", "👍", "👎", "😂", "😮", "😢"]
    /// Signal lets you edit or delete a message for everyone this long after sending it.
    static let changeWindow: TimeInterval = 24 * 60 * 60

    /// Our own message, sent, not deleted, within the window (the core checks this again).
    static func canDelete(_ m: Message, me: String?, now: Date = .now) -> Bool {
        guard let me, m.author == me, m.isOutgoing, !m.deleted, [.sent, .delivered, .read].contains(m.status) else {
            return false
        }
        return now.timeIntervalSince1970 * 1000 - Double(m.sentAt) <= changeWindow * 1000
    }

    /// As `canDelete`, and it has text to edit whose mentions the composer can hold (one
    /// placeholder each, inside the text): an edit would lose any other. Not a reply to a story:
    /// an edit goes without the story it answers.
    static func canEdit(_ m: Message, me: String?, now: Date = .now) -> Bool {
        let length = (m.body ?? "").utf16.count
        return canDelete(m, me: me, now: now) && length > 0 && m.story == nil
            && m.ranges.allSatisfy {
                guard case .mention = $0.style else { return true }
                return $0.length == 1 && Int($0.start) < length
            }
    }

    /// A picked character that can be a reaction: one emoji, as a picker gives it. That is one
    /// character made only of emoji and their joiners that begins as an emoji: one shown as an emoji
    /// alone (😀, a flag's letter), in its emoji form (❤️), with a skin tone on an emoji that takes
    /// one (☝🏽), or a keycap (1️⃣), the only way a digit, "#" or "*" is one. The rest of a longer
    /// one (joined emoji 👩‍👩‍👧, a flag) isn't checked. Not text: a digit or symbol without its
    /// keycap or emoji form ("1", "1️", "#", "©"), letters with marks or not, punctuation, space, or
    /// two emoji.
    static func isReaction(_ s: String) -> Bool {
        let scalars = Array(s.unicodeScalars)
        guard s.count == 1, let first = scalars.first, first.properties.isEmoji,
            // the joiners are the emoji components that aren't emoji: the joiner, the emoji form,
            // the keycap and the tags (a subdivision's flag)
            scalars.allSatisfy({
                $0.properties.isEmoji || [0x200D, 0xFE0F, 0x20E3].contains($0.value)
                    || (0xE0020...0xE007F).contains($0.value)
            })
        else { return false }
        // a digit, "#" or "*" (the only ASCII emoji) is an emoji only as a keycap
        if first.isASCII { return scalars.last == "\u{20E3}" }
        let second = scalars.dropFirst().first
        // a skin tone goes only on an emoji that takes one
        if second?.properties.isEmojiModifier == true { return first.properties.isEmojiModifierBase }
        return first.properties.isEmojiPresentation || second == "\u{FE0F}"
    }

    /// Our reaction among a message's reactions.
    static func mine(_ reactions: [Reaction], me: String?) -> String? {
        reactions.first { $0.reactor == me }?.emoji
    }

    /// What to send when `emoji` is chosen: our current reaction again takes it back, any other
    /// replaces it (one reaction each).
    static func reaction(choosing emoji: String, mine: String?) -> (emoji: String, remove: Bool) {
        emoji == mine ? (emoji, true) : (emoji, false)
    }

    struct PillEntry: Equatable {
        let emoji: String
        let count: Int
        let mine: Bool
    }

    /// The reaction pill: each emoji once with how many, most first, ours marked.
    static func pill(_ reactions: [Reaction], me: String?) -> [PillEntry] {
        var order: [String] = []
        var counts: [String: Int] = [:]
        for r in reactions {
            if counts[r.emoji] == nil { order.append(r.emoji) }
            counts[r.emoji, default: 0] += 1
        }
        return order.map { PillEntry(emoji: $0, count: counts[$0] ?? 0, mine: $0 == mine(reactions, me: me)) }
            .enumerated().sorted { ($1.element.count, $0.offset) < ($0.element.count, $1.offset) }.map(\.element)
    }

    /// ↑ in an empty composer: the newest message of ours that can still be edited.
    static func lastEditable(_ messages: [Message], me: String?, now: Date = .now) -> Message? {
        messages.last { canEdit($0, me: me, now: now) }
    }
}
