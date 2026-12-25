import RDXCore

extension SessionModel {
    /// Takes the viewer's saved choices. `nil` is a computer whose settings are not kept
    /// (`PlatformServices.settingsRoot` gave none): settings that cannot be loaded take the
    /// narrower meaning, so media stays inside Tailscale and the system's keys stay the
    /// system's.
    func adopt(settings saved: ViewerSettings?) {
        guard let saved else {
            isMediaInsideTailscale = true
            isSystemShortcutsOn = false
            return
        }
        isSystemShortcutsOn = saved.systemShortcuts
        isSwapOn = saved.modifierSwap
        pointerMode = saved.cursorMode
        isMediaInsideTailscale = saved.mediaInsideTailscale
        isShowingStatistics = saved.showStatistics
        shortcutKeys = saved.shortcutKeys
        isClipboardSyncOn = saved.clipboardSync
        isMicNoiseSuppressionOn = saved.micNoiseSuppression
    }
}
