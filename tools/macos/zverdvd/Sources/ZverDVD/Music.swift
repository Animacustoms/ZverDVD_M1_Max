import AVFoundation
import ZverCore

/// Plays the window's tune (`Chiptune`), round and round. Nothing of it exists until it is first turned on, and the
/// sound device is let go when it stops: the game needs both the cores and the device.
final class Music {
    private var engine: AVAudioEngine?
    private var player: AVAudioPlayerNode?
    private lazy var samples = Chiptune.samples()

    var plays: Bool { engine != nil }

    func set(_ on: Bool) {
        guard on != plays else { return }
        if on { start() } else { stop() }
    }

    private func start() {
        guard let format = AVAudioFormat(standardFormatWithSampleRate: Chiptune.rate, channels: 1),
              let turn = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(samples.count)),
              let channel = turn.floatChannelData?[0] else { return }
        turn.frameLength = AVAudioFrameCount(samples.count)
        for (i, x) in samples.enumerated() { channel[i] = x }
        let (engine, player) = (AVAudioEngine(), AVAudioPlayerNode())
        engine.attach(player)
        engine.connect(player, to: engine.mainMixerNode, format: format)
        // (No sound device: the window stays silent.)
        guard (try? engine.start()) != nil else { return }
        player.scheduleBuffer(turn, at: nil, options: .loops)
        player.play()
        (self.engine, self.player) = (engine, player)
    }

    private func stop() {
        player?.stop()
        engine?.stop()
        (engine, player) = (nil, nil)
    }

    /// What is heard now, for the logo.
    func bars() -> [Int] {
        guard let player, let now = player.lastRenderTime, now.isSampleTimeValid, let at = player.playerTime(forNodeTime: now) else { return [] }
        return Chiptune.bars(samples, at: Int(max(0, at.sampleTime)) % max(1, samples.count))
    }
}
