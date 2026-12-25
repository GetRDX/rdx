export interface AudioChallenge {
  schema_version: 1;
  sample_rate: 48000;
  channels: 2;
  amplitude: number;
  tone_ms: number;
  gap_ms: number;
  lead_ms: number;
  tail_ms: number;
  steps: ReadonlyArray<{ readonly left_hz: number; readonly right_hz: number }>;
}

export interface AudioDetection {
  detected: boolean;
  matched_steps: number;
  total_steps: number;
  analyzed_windows: number;
  resets: number;
  sample_rate: number;
  channels: 2;
  minimum_purity: number | null;
  minimum_channel_ratio: number | null;
}

export function createAudioDetector(
  challenge: AudioChallenge,
  sampleRate: number,
): {
  consume(left: Float32Array, right: Float32Array): void;
  result(): AudioDetection;
};
