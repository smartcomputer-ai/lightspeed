import { MAX_DICTATION_AUDIO_BYTES } from "@lightspeed-ai/platform-shared";

export interface AudioCapture {
  result: Promise<Blob>;
  stop: () => void;
  name: string;
  /// Current input level from 0 to 1, or undefined while no live meter is
  /// running (unsupported browser, demo build, or recording over). The UI then
  /// shows an idle animation instead of a level.
  level?: () => number | undefined;
}

interface Meter { level: () => number; close: () => void }

/// A level meter needs an AudioContext, and constructing a default one makes
/// Chrome open the audio output device, which can block the page for seconds.
/// A context created with `sinkId: { type: "none" }` renders to no device, so
/// it is the only kind built here. Browsers that understand that option also
/// have `AudioContext.prototype.setSinkId` (Chrome 110+, Edge); others (Firefox,
/// Safari) would ignore the option and open the default output, so they get no
/// meter. The check reads the prototype and never constructs a context.
function supportsSilentAudioContext(): boolean {
  try {
    return typeof globalThis.AudioContext === "function" && "setSinkId" in globalThis.AudioContext.prototype;
  } catch {
    return false;
  }
}

/// Reads the microphone's loudness beside the recorder. The meter is only
/// feedback, so any failure leaves it absent and the recording untouched.
function levelMeter(stream: MediaStream): Meter | undefined {
  if (!supportsSilentAudioContext()) return;
  let context: AudioContext | undefined;
  const close = () => { try { void context?.close().catch(() => {}); } catch { /* already closed */ } };
  try {
    context = new AudioContext({ sinkId: { type: "none" } } as AudioContextOptions);
    // Chrome starts a context suspended without a recent user gesture, which
    // would leave the meter flat for the whole recording.
    if (context.state === "suspended") void context.resume().catch(() => {});
    const analyser = context.createAnalyser();
    analyser.fftSize = 512;
    context.createMediaStreamSource(stream).connect(analyser);
    const samples = new Uint8Array(analyser.fftSize);
    return {
      level: () => {
        analyser.getByteTimeDomainData(samples);
        let sum = 0;
        for (const sample of samples) sum += ((sample - 128) / 128) ** 2;
        // Speech sits around 0.02–0.2 RMS; scale so normal speech fills the meter.
        return Math.min(1, Math.sqrt(sum / samples.length) * 4);
      },
      close,
    };
  } catch {
    close();
    return;
  }
}

export const isDemoDictation = import.meta.env.MODE === "demo";
const formats = [
  ["audio/webm;codecs=opus", "webm"],
  ["audio/mp4", "m4a"],
  ["audio/ogg;codecs=opus", "ogg"],
  ["audio/webm", "webm"],
] as const;

export function audioCaptureUnavailableReason(): string | undefined {
  if (isDemoDictation) return;
  if (!globalThis.isSecureContext) return "Dictation requires HTTPS or localhost.";
  if (!navigator.mediaDevices?.getUserMedia || !globalThis.MediaRecorder) return "Audio recording is not supported by this browser.";
}

export async function startAudioCapture(signal: AbortSignal, onError: (error: Error) => void): Promise<AudioCapture> {
  if (isDemoDictation) {
    let finish!: (blob: Blob) => void;
    const result = new Promise<Blob>((resolve) => { finish = resolve; });
    return {
      result, name: "demo.webm", stop: () => finish(new Blob(["demo audio"], { type: "audio/webm" })),
    };
  }
  const { MediaRecorder } = await import("extendable-media-recorder");
  signal.throwIfAborted();
  const format = formats.find(([mime]) => MediaRecorder.isTypeSupported(mime));
  if (!format) throw new Error("This browser cannot record a supported audio format.");
  const stream = await navigator.mediaDevices.getUserMedia({ audio: { channelCount: 1 }, video: false });
  // The meter is built on the first level read, which only happens once
  // recording runs, so starting a recording never waits on Web Audio.
  // Undefined: not tried yet; null: unavailable or closed.
  let meter: Meter | null | undefined;
  const release = () => {
    meter?.close();
    meter = null;
    stream.getTracks().forEach((track) => track.stop());
  };
  if (signal.aborted) { release(); signal.throwIfAborted(); }
  try {
    const recorder = new MediaRecorder(stream, { mimeType: format[0], audioBitsPerSecond: 64_000 });
    const chunks: Blob[] = [];
    let bytes = 0;
    let settled = false;
    let resolve!: (blob: Blob) => void;
    let reject!: (error: Error) => void;
    const result = new Promise<Blob>((yes, no) => { resolve = yes; reject = no; });
    // Recording errors can happen before the user asks for the result.
    void result.catch(() => {});
    const stop = () => {
      if (recorder.state !== "inactive") recorder.stop();
      release();
    };
    const cleanup = () => {
      signal.removeEventListener("abort", abort);
      stream.getTracks().forEach((track) => track.removeEventListener("ended", ended));
      recorder.ondataavailable = null;
      recorder.onerror = null;
      recorder.onstop = null;
      release();
    };
    const fail = (error: Error, notify: boolean) => {
      if (settled) return;
      settled = true;
      try { stop(); } finally { cleanup(); }
      chunks.length = 0;
      reject(error);
      if (notify) onError(error);
    };
    const ended = () => fail(new Error("Microphone disconnected. Try recording again."), true);
    const abort = () => fail(new DOMException("Recording cancelled", "AbortError"), false);
    recorder.ondataavailable = (event) => {
      bytes += event.data.size;
      if (bytes > MAX_DICTATION_AUDIO_BYTES) { fail(new Error("Recording exceeds 25 MiB. Try a shorter recording."), true); return; }
      if (event.data.size) chunks.push(event.data);
    };
    recorder.onerror = () => fail(new Error("Recording failed. Check your microphone and try again."), true);
    recorder.onstop = () => {
      if (settled) return;
      settled = true;
      const blob = new Blob(chunks, { type: recorder.mimeType || format[0] });
      cleanup();
      chunks.length = 0;
      resolve(blob);
    };
    stream.getTracks().forEach((track) => track.addEventListener("ended", ended, { once: true }));
    signal.addEventListener("abort", abort, { once: true });
    try { recorder.start(1000); } catch (error) { cleanup(); throw error; }
    const level = () => {
      if (settled || recorder.state !== "recording") return undefined;
      if (meter === undefined) meter = levelMeter(stream) ?? null;
      try {
        return meter?.level();
      } catch {
        meter?.close();
        meter = null;
        return undefined;
      }
    };
    return { result, stop, name: `dictation.${format[1]}`, level };
  } catch (error) { release(); throw error; }
}
