import SwiftUI

/// The state card over the last frame, with the sentences of the core.
struct StateCardOverlay: View {
    let model: SessionModel

    var body: some View {
        if let card = model.card {
            VStack(spacing: 12) {
                if let title = card.title {
                    Text(title).font(.system(size: 15, weight: .semibold))
                }
                if let sentence = card.sentence {
                    Text(sentence)
                        .font(.system(size: 13))
                        .multilineTextAlignment(.center)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if !card.buttons.isEmpty {
                    HStack(spacing: 8) {
                        ForEach(Array(card.buttons.enumerated()), id: \.element.id) { index, button in
                            if index == 0 {
                                Button(button.title, action: button.perform)
                                    .buttonStyle(.borderedProminent)
                                    .tint(Color.rdxAccent)
                                    .keyboardShortcut(.defaultAction)
                            } else {
                                Button(button.title, action: button.perform)
                                    .buttonStyle(.bordered)
                            }
                        }
                    }
                }
            }
            .padding(24)
            .frame(maxWidth: 420)
            .glassSurface(radius: 12)
            .environment(\.colorScheme, .dark)
            .accessibilityElement(children: .contain)
        }
    }
}

/// The statistics panel, top right, in monospaced digits. The rows scroll where the window is
/// too short for all of them (the host's rows grew it by nine), and the button stays in view.
struct StatsPanel: View {
    let model: SessionModel

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            ScrollView(.vertical) {
                VStack(alignment: .leading, spacing: 2) {
                    ForEach(model.statRows, id: \.label) { row in
                        HStack(alignment: .firstTextBaseline) {
                            Text(row.label).foregroundStyle(Color.white.opacity(0.7))
                            Spacer(minLength: 16)
                            Text(row.value).monospacedDigit().multilineTextAlignment(.trailing)
                        }
                        .accessibilityElement(children: .combine)
                    }
                }
            }
            .scrollBounceBehavior(.basedOnSize)
            Button(model.didCopyDiagnostics ? Words.all.diagnosticsCopied : Words.all.copyDiagnostics) {
                model.actions?.copyDiagnostics()
            }
            .buttonStyle(.plain)
            .foregroundStyle(model.didCopyDiagnostics ? Color.rdxAccentOnDark : Color.white.opacity(0.75))
        }
        .font(.system(size: 11))
        .foregroundStyle(Color.white)
        .padding(12)
        .frame(width: ChromeLayout.statsWidth)
        .glassSurface(radius: 8)
        .environment(\.colorScheme, .dark)
    }
}

/// The poor-connection toast: the pill's material, an amber dot, one line and its actions.
struct ToastOverlay: View {
    let model: SessionModel

    var body: some View {
        if let toast = model.toast {
            VStack(alignment: .leading, spacing: 6) {
                HStack(alignment: .top, spacing: 8) {
                    Circle()
                        .fill(Color.orange)
                        .frame(width: 8, height: 8)
                        .padding(.top, 4)
                    Text(toast.message)
                        .font(.system(size: 13))
                        .foregroundStyle(Color.white)
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer(minLength: 4)
                    Button { model.actions?.dismissToast() } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 11, weight: .medium))
                            .frame(width: 20, height: 20)
                            .contentShape(Circle())
                    }
                    .buttonStyle(.plain)
                    .foregroundStyle(Color.white.opacity(0.7))
                    .help(Words.all.close)
                    .accessibilityLabel(Words.all.close)
                }
                if !toast.actions.isEmpty {
                    HStack(spacing: 12) {
                        ForEach(Array(toast.actions.enumerated()), id: \.offset) { _, action in
                            Button(action.title, action: action.perform)
                                .buttonStyle(.plain)
                                .font(.system(size: 13, weight: .medium))
                                .foregroundStyle(Color.rdxAccentOnDark)
                        }
                    }
                    .padding(.leading, 16)
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            // A sentence and its actions can be wider than a 480 pt window: it wraps, and the
            // window's margins stay free on both sides.
            .frame(minHeight: ChromeLayout.pillHeight)
            .frame(maxWidth: ChromeLayout.toastMaxWidth)
            .glassSurface(radius: 14)
            .shadow(color: .black.opacity(0.35), radius: 8, y: 2)
            .environment(\.colorScheme, .dark)
            .onHover { model.isPointerOverToast = $0 }
        }
    }
}
