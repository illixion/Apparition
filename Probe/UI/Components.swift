import SwiftUI

/// An app's icon from its source's iconURL, or a lettered tile when there is none (github:
/// sources carry no icon) or it fails to load.
struct AppIconView: View {
    let url: URL?
    let name: String
    var size: CGFloat = 64

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: size * 0.225, style: .continuous)
        Group {
            if let url {
                AsyncImage(url: url) { phase in
                    if case .success(let image) = phase {
                        image.resizable().scaledToFill()
                    } else {
                        placeholder
                    }
                }
            } else {
                placeholder
            }
        }
        .frame(width: size, height: size)
        .clipShape(shape)
        .overlay(shape.strokeBorder(.white.opacity(0.15), lineWidth: 0.5))
        .accessibilityHidden(true)
    }

    private var placeholder: some View {
        ZStack {
            LinearGradient(colors: [.indigo.opacity(0.8), .purple.opacity(0.6)], startPoint: .topLeading, endPoint: .bottomTrailing)
            Text(name.prefix(1).uppercased())
                .font(.system(size: size * 0.45, weight: .semibold, design: .rounded))
                .foregroundStyle(.white)
        }
    }
}

/// A small capsule carrying a state: an expiry, a step's status.
/// A literal `text` is looked up in the String Catalog; a `String` variable is shown as it is
/// (models localize what they produce).
struct StatusPill: View {
    let text: Text
    let systemImage: String
    let tint: Color

    init(text: LocalizedStringKey, systemImage: String, tint: Color) {
        self.text = Text(text)
        self.systemImage = systemImage
        self.tint = tint
    }

    /// For a literal that needs a translator comment: `Text("Done", comment: "…")`.
    init(text: Text, systemImage: String, tint: Color) {
        self.text = text
        self.systemImage = systemImage
        self.tint = tint
    }

    @_disfavoredOverload
    init<S: StringProtocol>(text: S, systemImage: String, tint: Color) {
        self.text = Text(text)
        self.systemImage = systemImage
        self.tint = tint
    }

    var body: some View {
        Label { text } icon: { Image(systemName: systemImage) }
            .font(.caption.weight(.semibold))
            .foregroundStyle(tint)
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .background(tint.opacity(0.18), in: Capsule())
            // A pill reads as one word; translations longer than the English must not wrap it.
            .lineLimit(1)
            .fixedSize()
    }
}

/// The rounded platter cards and step panels sit on inside the window's glass.
struct Card<Content: View>: View {
    var padding: CGFloat = 24
    @ViewBuilder let content: Content

    var body: some View {
        content
            .padding(padding)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 28, style: .continuous))
    }
}

/// A line of secondary text with an icon, for errors and hints under a control.
/// A literal `text` is looked up in the String Catalog; a `String` variable is shown as it is.
struct Note: View {
    enum Kind { case info, warning, error, success }
    let text: Text
    var kind: Kind = .info

    init(text: LocalizedStringKey, kind: Kind = .info) {
        self.text = Text(text)
        self.kind = kind
    }

    /// For a literal that needs a translator comment, or text assembled from `Text`s.
    init(text: Text, kind: Kind = .info) {
        self.text = text
        self.kind = kind
    }

    @_disfavoredOverload
    init<S: StringProtocol>(text: S, kind: Kind = .info) {
        self.text = Text(text)
        self.kind = kind
    }

    var body: some View {
        Label {
            text.selectableText()
        } icon: {
            Image(systemName: icon)
        }
        .font(.callout)
        .foregroundStyle(color)
    }

    private var icon: String {
        switch kind {
        case .info: "info.circle"
        case .warning: "exclamationmark.triangle"
        case .error: "xmark.octagon"
        case .success: "checkmark.circle"
        }
    }

    private var color: Color {
        switch kind {
        case .info: .secondary
        case .warning: .orange
        case .error: .red
        case .success: .green
        }
    }
}

/// A one-time code field: keeps ASCII digits only (a pasted or system-keyboard code can carry
/// spaces, separators or non-ASCII digits that the device rejects), stops at `length`, and
/// calls `onComplete` once when the last digit arrives. `onRawInput` sees the character and
/// unicode-scalar counts of what the field actually received, for diagnostics; never the text.
struct DigitCodeField: View {
    /// The placeholder, such as "000000": not language, so it isn't localized.
    let title: String
    @Binding var code: String
    var length = 6
    var contentType: UITextContentType? = .oneTimeCode
    var onRawInput: ((_ characters: Int, _ scalars: Int) -> Void)? = nil
    let onComplete: (String) -> Void
    @FocusState private var focused: Bool

    /// ASCII 0-9 only: `isNumber` alone also admits fullwidth, Arabic-Indic and other digits.
    static func digits(in raw: String, length: Int) -> String {
        String(raw.filter { $0.isASCII && $0.isNumber }.prefix(length))
    }

    var body: some View {
        TextField(text: Binding(get: { code }, set: { raw in
            onRawInput?(raw.count, raw.unicodeScalars.count)
            let digits = Self.digits(in: raw, length: length)
            let completes = digits.count == length && code.count != length
            code = digits
            if completes { onComplete(digits) }
        })) { Text(verbatim: title) }
        .font(.system(.title, design: .monospaced).weight(.semibold))
        .multilineTextAlignment(.center)
        .keyboardType(.numberPad)
        .textContentType(contentType)
        .autocorrectionDisabled()
        .textInputAutocapitalization(.never)
        .focused($focused)
        .frame(width: 260)
        .padding(.vertical, 12)
        .background(.thinMaterial, in: RoundedRectangle(cornerRadius: 16, style: .continuous))
        .overlay(alignment: .bottom) {
            Text("\(code.count) of \(length) digits")
                .font(.caption2)
                .foregroundStyle(.secondary)
                .offset(y: 22)
        }
        .padding(.bottom, 20)
        .onAppear { focused = true }
    }
}

extension Date {
    /// "in 5 days", "2 hours ago".
    var relativeToNow: String {
        relativeDescription(for: self)
    }

    /// Rounds the short signing window to the nearest whole day. RelativeDateTimeFormatter
    /// truncates partial days, so a profile renewed for seven days appeared as six immediately.
    var relativeToNowRoundedDays: String {
        let now = Date()
        let remaining = timeIntervalSince(now)
        let magnitude = abs(remaining)
        guard magnitude >= 36 * 60 * 60, magnitude <= 10 * 24 * 60 * 60 else {
            return relativeDescription(for: self, relativeTo: now)
        }
        let days = Int((magnitude / (24 * 60 * 60)).rounded())
        // The system words it ("in 5 days", "vor 2 Tagen"), from whole days rather than the date.
        let formatter = RelativeDateTimeFormatter()
        formatter.unitsStyle = .full
        return formatter.localizedString(from: DateComponents(day: remaining > 0 ? days : -days))
    }

    private func relativeDescription(for date: Date, relativeTo now: Date = Date()) -> String {
        let formatter = RelativeDateTimeFormatter()
        formatter.unitsStyle = .full
        formatter.dateTimeStyle = .named
        return formatter.localizedString(for: date, relativeTo: now)
    }

    static func iso(_ text: String?) -> Date? {
        text.flatMap { try? Date($0, strategy: Date.ISO8601FormatStyle(includingFractionalSeconds: true)) }
    }
}

// MARK: - Platform fallbacks

extension View {
    /// Selectable text where the platform has selection (not tvOS, which moves focus instead).
    @ViewBuilder
    func selectableText() -> some View {
        #if os(tvOS)
        self
        #else
        textSelection(.enabled)
        #endif
    }

    /// A bordered text field; tvOS draws its own focusable field.
    @ViewBuilder
    func roundedFieldStyle() -> some View {
        #if os(tvOS)
        self
        #else
        textFieldStyle(.roundedBorder)
        #endif
    }
}

/// DisclosureGroup, which tvOS lacks. There it's a button that opens the content on a
/// page of its own: shown inline it made a section long enough that moving focus between
/// its buttons scrolled a whole screen.
struct Disclosure<Content: View>: View {
    let title: Text
    @ViewBuilder let content: () -> Content
    @State private var open = false

    init(_ title: LocalizedStringKey, @ViewBuilder content: @escaping () -> Content) {
        self.title = Text(title)
        self.content = content
    }

    @_disfavoredOverload
    init<S: StringProtocol>(_ title: S, @ViewBuilder content: @escaping () -> Content) {
        self.title = Text(title)
        self.content = content
    }

    var body: some View {
        #if os(tvOS)
        Button {
            open = true
        } label: {
            Label { title } icon: { Image(systemName: "info.circle") }
        }
        .focusRow()
        .panel(isPresented: $open) {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    title.font(.title2.weight(.bold)).focusable()
                    content()
                }
                .padding(60)
                .frame(maxWidth: 1200, alignment: .leading)
            }
        }
        #else
        DisclosureGroup(content: content) { title }
        #endif
    }
}

extension View {
    /// A sheet; full screen on tvOS, where a sheet is a small floating card that clips a form.
    /// The remote's Menu button dismisses it there.
    @ViewBuilder
    func panel<Content: View>(isPresented: Binding<Bool>, @ViewBuilder content: @escaping () -> Content) -> some View {
        #if os(tvOS)
        // A cover draws no backdrop of its own on tvOS, so the screen behind would show through.
        fullScreenCover(isPresented: isPresented) {
            content().background(Color(white: 0.07).ignoresSafeArea())
        }
        #else
        sheet(isPresented: isPresented, content: content)
        #endif
    }

    /// A sheet's minimum size on visionOS and iPad. tvOS presents it full screen, and an
    /// iPhone (compact width) gives it the screen's width, which is narrower than these.
    @ViewBuilder
    func sheetFrame(minWidth: CGFloat, minHeight: CGFloat) -> some View {
        #if os(tvOS)
        self
        #else
        modifier(SheetFrame(minWidth: minWidth, minHeight: minHeight))
        #endif
    }
}

extension View {
    /// A confirmation dialog for one row's `item`, attached to the control that asks for it:
    /// iOS shows the dialog as a popover pointing at the view it's attached to, so one dialog
    /// on a whole list points at the middle of the list.
    func confirmation<Item: Identifiable, Actions: View, Message: View>(
        _ title: LocalizedStringKey, item: Binding<Item?>, for id: Item.ID,
        @ViewBuilder actions: @escaping (Item) -> Actions, @ViewBuilder message: @escaping (Item) -> Message
    ) -> some View {
        confirmation(Text(title), item: item, for: id, actions: actions, message: message)
    }

    /// The same with a title made at runtime (a process's name), shown as it is.
    @_disfavoredOverload
    func confirmation<S: StringProtocol, Item: Identifiable, Actions: View, Message: View>(
        _ title: S, item: Binding<Item?>, for id: Item.ID,
        @ViewBuilder actions: @escaping (Item) -> Actions, @ViewBuilder message: @escaping (Item) -> Message
    ) -> some View {
        confirmation(Text(title), item: item, for: id, actions: actions, message: message)
    }

    func confirmation<Item: Identifiable, Actions: View, Message: View>(
        _ title: Text, item: Binding<Item?>, for id: Item.ID,
        @ViewBuilder actions: @escaping (Item) -> Actions, @ViewBuilder message: @escaping (Item) -> Message
    ) -> some View {
        confirmationDialog(title, isPresented: Binding(get: { item.wrappedValue?.id == id }, set: { if !$0 { item.wrappedValue = nil } }),
                           titleVisibility: .visible, presenting: item.wrappedValue, actions: actions, message: message)
    }
}

#if !os(tvOS)
private struct SheetFrame: ViewModifier {
    let minWidth: CGFloat
    let minHeight: CGFloat
    @Environment(\.horizontalSizeClass) private var sizeClass

    func body(content: Content) -> some View {
        if sizeClass == .compact {
            content
        } else {
            content.frame(minWidth: minWidth, minHeight: minHeight)
        }
    }
}
#endif

extension View {
    /// A row of controls as one full-width focus section on tvOS. The focus engine only
    /// moves up or down to something whose frame overlaps the focused control's column, so
    /// from a button on the right of one row it couldn't reach a button on the left of the
    /// row above, and focus got stuck. Nothing elsewhere.
    @ViewBuilder
    func focusRow() -> some View {
        #if os(tvOS)
        frame(maxWidth: .infinity, alignment: .leading).focusSection()
        #else
        self
        #endif
    }
}

extension View {
    /// Text that can take focus on tvOS, where a screen scrolls only to bring the focused
    /// control into view: text after the last control would otherwise never be scrolled to.
    @ViewBuilder
    func focusableText() -> some View {
        #if os(tvOS)
        focusable()
        #else
        self
        #endif
    }

    /// A field that spans its row on tvOS, so moving focus up or down from it finds what's
    /// above or below (the tab bar, centred) instead of nothing in a narrow right-hand column.
    @ViewBuilder
    func wideFieldOnTV() -> some View {
        #if os(tvOS)
        frame(maxWidth: .infinity)
        #else
        self
        #endif
    }
}

/// Ends the refresh or install under way (`LibraryModel.stop`), shown beside its progress.
struct StopButton: View {
    let library: LibraryModel

    var body: some View {
        Button(role: .destructive) {
            library.stop()
        } label: {
            if library.stopping {
                Label { Text("Stopping…", comment: "Stop button while the refresh or install is ending") } icon: { Image(systemName: "stop.fill") }
            } else {
                Label { Text("Stop", comment: "Button that ends the refresh or install under way") } icon: { Image(systemName: "stop.fill") }
            }
        }
        .buttonStyle(.bordered)
        .disabled(library.stopping)
    }
}

/// Notices that appear at the top of a screen (the app limit, a certificate that lives on another device, an install
/// error) are scrolled to once, when they appear or change, so a person down the list doesn't miss them. It follows
/// the notice, never the screen: nothing re-scrolls while the same notice stays, and a person who scrolls away from it
/// isn't pulled back.
enum Attention {
    static let id = "attention-notice"
}

extension View {
    /// Marks the notice `scrollsToAttention` brings into view.
    func attentionNotice() -> some View { id(Attention.id) }

    /// Inside a `ScrollViewReader`: scrolls to the `attentionNotice` each time `key` changes to a new non-nil value.
    func scrollsToAttention(_ proxy: ScrollViewProxy, key: String?) -> some View {
        onChange(of: key) { _, new in
            guard new != nil else { return }
            withAnimation { proxy.scrollTo(Attention.id, anchor: .top) }
        }
    }
}
