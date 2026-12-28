import { useCallback, useEffect, useRef, useState } from "react";
import { mediaUrl, type AudioTrackMix, type EditTimeline, type TimeRange } from "../types/ipc";
import { prefetchAudioBlob } from "../utils/audioPreviewCache";

interface UseMultiTrackPlayerArgs {
  videoPath: string;
  audioPreviewPaths: string[];
  audioTracks: AudioTrackMix[];
  hasAudioTracks?: boolean;
  timeline: EditTimeline;
  blanks: TimeRange[];
  playableStart: number;
  playableEnd: number;
  isTrimming?: boolean;
  previewVolume: number;
  previewMuted: boolean;
}

// Small trailing epsilon avoids false 1-frame blank flashes from MP4/float rounding
// right at a clip's start edge after a leading blank.
const BLANK_END_EPS = 0.02;

function isTimeInRanges(t: number, ranges: TimeRange[]): boolean {
  return ranges.some((r) => {
    const end = r.end - r.start > BLANK_END_EPS * 2 ? r.end - BLANK_END_EPS : r.end;
    return t >= r.start && t < end;
  });
}

function computeBoostGain(masterVol: number): number {
  const clamped = Math.min(5, Math.max(0, masterVol));
  // Perceptual loudness curve above 100% so 300%-500% feels genuinely loud
  return clamped <= 1 ? clamped : Math.pow(clamped, 1.45);
}

/**
 * Keeps a muted HTML5 `<video>` synchronized with N independent `.m4a` `<audio>` tracks
 * with live mute/volume sliders, an editor-only preview master volume (with soft limiter), and cut-skipping.
 * Blank spaces play through cleanly as silent black frames without skipping to the next clip.
 */
export function useMultiTrackPlayer({
  videoPath,
  audioPreviewPaths,
  audioTracks,
  hasAudioTracks,
  timeline,
  blanks,
  playableStart,
  playableEnd,
  isTrimming = false,
  previewVolume,
  previewMuted,
}: UseMultiTrackPlayerArgs) {
  const videoRef = useRef<HTMLVideoElement | null>(null);
  const audioElsRef = useRef<HTMLAudioElement[]>([]);
  const audioCtxRef = useRef<AudioContext | null>(null);
  const limiterRef = useRef<DynamicsCompressorNode | null>(null);
  const trackGainsRef = useRef<GainNode[]>([]);
  const [playing, setPlaying] = useState(false);
  const [currentTime, setCurrentTime] = useState(0);
  const [inBlank, setInBlank] = useState(false);
  const latestAudioTracksRef = useRef(audioTracks);
  const latestPreviewVolRef = useRef(previewVolume);
  const latestPreviewMutedRef = useRef(previewMuted);
  const inBlankRef = useRef(false);
  const playingRef = useRef(false);
  const playSessionRef = useRef(0);
  const cancelPendingAudioStartRef = useRef<(() => void) | null>(null);
  const lastAudioSyncAtRef = useRef<WeakMap<HTMLAudioElement, number>>(new WeakMap());
  const lastGlobalSeekAtRef = useRef(0);
  const lastReportedTimeRef = useRef(0);

  latestAudioTracksRef.current = audioTracks;
  latestPreviewVolRef.current = previewVolume;
  latestPreviewMutedRef.current = previewMuted;
  inBlankRef.current = inBlank;
  playingRef.current = playing;

  const getAudioContext = useCallback(() => {
    if (!audioCtxRef.current && typeof AudioContext !== "undefined") {
      const ctx = new AudioContext();
      const comp = ctx.createDynamicsCompressor();
      comp.threshold.value = -2;
      comp.knee.value = 6;
      comp.ratio.value = 12;
      comp.attack.value = 0.002;
      comp.release.value = 0.08;
      comp.connect(ctx.destination);
      audioCtxRef.current = ctx;
      limiterRef.current = comp;
    }
    return audioCtxRef.current;
  }, []);

  // Load each `.m4a` track into a same-origin Blob URL so Web Audio GainNode (0%–300%)
  // is never CORS-tainted/silenced by WebView2's custom protocol handler.
  useEffect(() => {
    let cancelled = false;
    const blobUrls: string[] = [];
    const pendingListeners: Array<() => void> = [];

    audioElsRef.current.forEach((el) => {
      el.pause();
      el.src = "";
    });
    trackGainsRef.current.forEach((g) => {
      try {
        g.disconnect();
      } catch {
        // ignore
      }
    });
    audioElsRef.current = [];
    trackGainsRef.current = [];

    if (audioPreviewPaths.length === 0) {
      return;
    }

    const ctx = getAudioContext();
    const created: Array<HTMLAudioElement | undefined> = new Array(audioPreviewPaths.length);
    const sources: Array<MediaElementAudioSourceNode | undefined> = new Array(audioPreviewPaths.length);
    const gains: Array<GainNode | undefined> = new Array(audioPreviewPaths.length);

    // Attach each track the instant its blob resolves (no Promise.all barrier)
    // and reuse pre-warmed blobs from audioPreviewCache for near-0ms cold starts.
    audioPreviewPaths.forEach((p, idx) => {
      (async () => {
        const blob = await prefetchAudioBlob(p);
        if (cancelled) return;

        let url: string;
        let isBlob = false;
        if (blob) {
          url = URL.createObjectURL(blob);
          blobUrls.push(url);
          isBlob = true;
        } else {
          url = mediaUrl(p);
        }

        const masterVol = computeBoostGain(latestPreviewVolRef.current);
        const pMuted = latestPreviewMutedRef.current || inBlankRef.current;
        const track = latestAudioTracksRef.current[idx];
        const el = new Audio(url);
        el.preload = "auto";
        const targetGain =
          pMuted || (track && track.muted) ? 0 : (track ? track.volume : 1) * masterVol;

        if (ctx && isBlob) {
          try {
            const src = ctx.createMediaElementSource(el);
            const gain = ctx.createGain();
            gain.gain.value = targetGain;
            src.connect(gain);
            gain.connect(limiterRef.current ?? ctx.destination);
            sources[idx] = src;
            gains[idx] = gain;
            trackGainsRef.current[idx] = gain;
            el.muted = false;
            el.volume = 1;
          } catch {
            el.muted = pMuted || Boolean(track?.muted);
            el.volume = Math.min(1, Math.max(0, targetGain));
          }
        } else {
          el.muted = pMuted || Boolean(track?.muted);
          el.volume = Math.min(1, Math.max(0, targetGain));
        }

        created[idx] = el;
        audioElsRef.current[idx] = el;

        // Sync with video if user already pressed play while tracks were loading
        const v = videoRef.current;
        if (v) {
          try {
            el.currentTime = v.currentTime;
            lastAudioSyncAtRef.current.set(el, performance.now());
            if (!v.paused) {
              const startLoadedTrack = () => {
                if (cancelled || v.paused) return;
                if (ctx && ctx.state === "suspended") {
                  ctx.resume().catch(() => {});
                }
                if (Math.abs(el.currentTime - v.currentTime) > 0.025) {
                  el.currentTime = v.currentTime;
                }
                lastAudioSyncAtRef.current.set(el, performance.now());
                el.play().catch(() => {});
              };
              if (v.seeking) {
                const onSeeked = () => {
                  v.removeEventListener("seeked", onSeeked);
                  startLoadedTrack();
                };
                v.addEventListener("seeked", onSeeked);
                pendingListeners.push(() => v.removeEventListener("seeked", onSeeked));
              } else {
                startLoadedTrack();
              }
            }
          } catch {
            // ignore
          }
        }
      })();
    });

    return () => {
      cancelled = true;
      pendingListeners.forEach((fn) => fn());
      created.forEach((el) => {
        if (!el) return;
        el.pause();
        el.src = "";
      });
      sources.forEach((s) => {
        try {
          s?.disconnect();
        } catch {
          // ignore
        }
      });
      gains.forEach((g) => {
        try {
          g?.disconnect();
        } catch {
          // ignore
        }
      });
      audioElsRef.current = [];
      trackGainsRef.current = [];
      blobUrls.forEach((u) => URL.revokeObjectURL(u));
    };
  }, [audioPreviewPaths, videoPath, getAudioContext]);

  // Apply live mute/volume + editor-only preview volume (0%–500%) without interrupting playback
  // (also silences preview audio while playhead is inside a blank space)
  useEffect(() => {
    const masterVol = computeBoostGain(previewVolume);
    const embedded = !(hasAudioTracks ?? audioPreviewPaths.length > 0);
    const effectiveMuted = previewMuted || inBlank;

    audioElsRef.current.forEach((el, idx) => {
      const track = audioTracks[idx];
      if (!track) return;
      const gain = trackGainsRef.current[idx];
      const targetGain =
        effectiveMuted || track.muted ? 0 : Math.max(0, track.volume * masterVol);
      if (gain) {
        gain.gain.value = targetGain;
        el.muted = false;
        el.volume = 1;
      } else {
        el.muted = effectiveMuted || track.muted;
        el.volume = Math.min(1, targetGain);
      }
    });

    const v = videoRef.current;
    if (v) {
      v.muted = !embedded || effectiveMuted;
      v.volume = Math.min(1, previewVolume);
    }
  }, [audioTracks, previewVolume, previewMuted, inBlank, hasAudioTracks, audioPreviewPaths.length]);

  const syncAudioTime = useCallback((t: number, play = false, forceSeek = true) => {
    const now = performance.now();
    if (play && audioCtxRef.current && audioCtxRef.current.state === "suspended") {
      audioCtxRef.current.resume().catch(() => {});
    }
    audioElsRef.current.forEach((a) => {
      try {
        const needsSeek = forceSeek || a.ended || Math.abs(a.currentTime - t) > 0.025;
        if (needsSeek) {
          a.currentTime = t;
          lastAudioSyncAtRef.current.set(a, now);
        }
        if (play && (a.paused || a.ended)) {
          a.play().catch(() => {});
          lastAudioSyncAtRef.current.set(a, now);
        }
      } catch {
        // Ignore if audio metadata not ready yet
      }
    });
  }, []);

  const cancelPendingAudioStart = useCallback(() => {
    if (cancelPendingAudioStartRef.current) {
      cancelPendingAudioStartRef.current();
      cancelPendingAudioStartRef.current = null;
    }
  }, []);

  useEffect(() => cancelPendingAudioStart, [cancelPendingAudioStart]);

  // Close the Web Audio context on unmount so its render thread never leaks across editor opens.
  useEffect(() => {
    return () => {
      const ctx = audioCtxRef.current;
      audioCtxRef.current = null;
      limiterRef.current = null;
      if (ctx) {
        ctx.close().catch(() => {});
      }
    };
  }, []);

  const seekTo = useCallback(
    (time: number, allowOutOfBounds = false) => {
      const clamped = allowOutOfBounds
        ? Math.max(0, Math.min(timeline.totalDuration, time))
        : Math.max(playableStart, Math.min(playableEnd, time));
      const v = videoRef.current;
      if (v) {
        try {
          v.currentTime = clamped;
        } catch {
          // ignore if media metadata isn't ready yet
        }
      }
      lastGlobalSeekAtRef.current = performance.now();
      lastReportedTimeRef.current = clamped;
      syncAudioTime(clamped, false, true);
      setCurrentTime(clamped);
      // Keep the reclaimed video frames visible while dragging a clip trim handle outward into a blank.
      const nowBlank = allowOutOfBounds ? false : isTimeInRanges(clamped, blanks);
      inBlankRef.current = nowBlank;
      setInBlank(nowBlank);
    },
    [playableStart, playableEnd, timeline.totalDuration, blanks, syncAudioTime]
  );

  // Snap playhead inside [playableStart, playableEnd] when leading/trailing blanks appear
  useEffect(() => {
    if (isTrimming || playableEnd <= playableStart) return;
    if (lastReportedTimeRef.current < playableStart - 0.001) {
      seekTo(playableStart);
    } else if (lastReportedTimeRef.current > playableEnd + 0.001) {
      seekTo(playableEnd);
    }
  }, [playableStart, playableEnd, isTrimming, seekTo]);

  const play = useCallback(() => {
    const v = videoRef.current;
    if (!v || !v.paused) return;
    cancelPendingAudioStart();
    const session = ++playSessionRef.current;
    const ctx = audioCtxRef.current;
    if (ctx && ctx.state === "suspended") {
      ctx.resume().catch(() => {});
    }
    if (v.currentTime < playableStart - BLANK_END_EPS || v.currentTime >= playableEnd - 0.05) {
      seekTo(playableStart);
    }
    const startAudioSynced = () => {
      if (playSessionRef.current !== session || v.paused) return;
      lastGlobalSeekAtRef.current = performance.now();
      syncAudioTime(v.currentTime, true, false);
    };

    playingRef.current = true;
    setPlaying(true);
    v.play().catch(() => {
      if (playSessionRef.current === session) {
        cancelPendingAudioStart();
        playingRef.current = false;
        setPlaying(false);
      }
    });

    // If video is still decoding the seek target (or buffering), wait until it arrives
    // before starting audio so audio doesn't race ahead and then get rewound (briefly
    // duplicated) by drift sync.
    if (v.seeking || v.readyState < 3) {
      let started = false;
      const cleanup = () => {
        v.removeEventListener("seeked", onReady);
        v.removeEventListener("canplay", onReady);
      };
      const onReady = () => {
        if (started || v.seeking || v.readyState < 3) return;
        started = true;
        cleanup();
        cancelPendingAudioStartRef.current = null;
        startAudioSynced();
      };
      cancelPendingAudioStartRef.current = cleanup;
      v.addEventListener("seeked", onReady);
      v.addEventListener("canplay", onReady);
    } else {
      startAudioSynced();
    }
  }, [cancelPendingAudioStart, seekTo, syncAudioTime, playableStart, playableEnd]);

  const pause = useCallback(() => {
    playSessionRef.current += 1;
    cancelPendingAudioStart();
    const v = videoRef.current;
    if (v) {
      if (!v.paused) {
        v.pause();
      }
      lastReportedTimeRef.current = v.currentTime;
      setCurrentTime(v.currentTime);
      const nowBlank = isTimeInRanges(v.currentTime, blanks);
      inBlankRef.current = nowBlank;
      setInBlank(nowBlank);
    }
    audioElsRef.current.forEach((a) => {
      if (!a.paused) a.pause();
    });
    const ctx = audioCtxRef.current;
    if (ctx && ctx.state === "running") {
      ctx.suspend().catch(() => {});
    }
    playingRef.current = false;
    setPlaying(false);
  }, [cancelPendingAudioStart, blanks]);

  const togglePlay = useCallback(() => {
    const v = videoRef.current;
    if (!v) return;
    if (v.paused) {
      play();
    } else {
      pause();
    }
  }, [play, pause]);

  // Keep playing state in sync if OS media keys or the browser pause the <video> externally.
  useEffect(() => {
    const v = videoRef.current;
    if (!v) return;
    const onNativePause = () => {
      if (!v.ended && playingRef.current) {
        pause();
      }
    };
    v.addEventListener("pause", onNativePause);
    return () => v.removeEventListener("pause", onNativePause);
  }, [videoPath, pause]);

  // High-frequency rAF loop ONLY while actively playing: updates playhead (~60Hz max React renders
  // even on 144Hz/240Hz monitors), plays smoothly through blank spaces, skips removed cuts,
  // loops at playableEnd, and corrects audio drift. When paused or unfocused, uses 0% CPU/GPU.
  useEffect(() => {
    if (!playing || playableEnd <= playableStart) return;
    let rafId = 0;
    const tick = () => {
      const v = videoRef.current;
      if (v) {
        let t = v.currentTime;
        if (!v.paused || (v.ended && playingRef.current)) {
          // Only skip cuts that are NOT visible blank spaces on the timeline
          const insideBlank = isTimeInRanges(t, blanks);
          if (!insideBlank) {
            const activeCut = timeline.cuts.find(
              (c) => t >= c.start && t < c.end - 0.03
            );
            if (activeCut) {
              // Jump to the next non-cut boundary (which may be a blank or a clip)
              const nextBlankInsideCut = blanks.find(
                (b) => b.start > t && b.start < activeCut.end
              );
              t = nextBlankInsideCut ? nextBlankInsideCut.start : activeCut.end;
              try {
                v.currentTime = t;
              } catch {
                // ignore if not seekable yet
              }
              lastGlobalSeekAtRef.current = performance.now();
              syncAudioTime(t, true, true);
            }
          }

          // Loop cleanly at playableEnd (including when the browser fires `ended` between frames)
          if (t >= playableEnd || (v.ended && playingRef.current)) {
            t = playableStart;
            try {
              v.currentTime = t;
            } catch {
              // ignore if not seekable yet
            }
            lastGlobalSeekAtRef.current = performance.now();
            if (v.paused) {
              v.play().catch(() => {});
            }
            syncAudioTime(t, true, true);
          }

          // Drift correction across independent <audio> tracks (skip while seeking or within
          // post-seek grace window so resuming never rewinds audio and briefly duplicates it)
          const now = performance.now();
          if (!v.seeking && now - lastGlobalSeekAtRef.current >= 250) {
            audioElsRef.current.forEach((a) => {
              if (a.paused || a.seeking || a.ended || a.readyState < 2) return;
              const lastTrackSync = lastAudioSyncAtRef.current.get(a) ?? 0;
              if (now - lastTrackSync < 250) return;
              if (Math.abs(a.currentTime - t) > 0.08) {
                a.currentTime = t;
                lastAudioSyncAtRef.current.set(a, now);
              }
            });
          }
        }
        const nowBlank = isTimeInRanges(t, blanks);
        if (nowBlank !== inBlankRef.current) {
          inBlankRef.current = nowBlank;
          setInBlank(nowBlank);
        }
        if (Math.abs(t - lastReportedTimeRef.current) >= 0.015) {
          lastReportedTimeRef.current = t;
          setCurrentTime(t);
        }
      }
      rafId = requestAnimationFrame(tick);
    };
    rafId = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(rafId);
  }, [playing, timeline, blanks, playableStart, playableEnd, syncAudioTime]);

  return {
    videoRef,
    playing,
    currentTime,
    inBlank,
    seekTo,
    play,
    pause,
    togglePlay,
    useEmbeddedAudio: !(hasAudioTracks ?? audioPreviewPaths.length > 0),
  };
}
