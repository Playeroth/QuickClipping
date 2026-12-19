import { useCallback, useEffect, useRef, useState } from "react";
import { mediaUrl, type AudioTrackMix, type EditTimeline, type TimeRange } from "../types/ipc";

interface UseMultiTrackPlayerArgs {
  videoPath: string;
  audioPreviewPaths: string[];
  audioTracks: AudioTrackMix[];
  timeline: EditTimeline;
  blanks: TimeRange[];
  playableStart: number;
  playableEnd: number;
  previewVolume: number;
  previewMuted: boolean;
}

function isTimeInRanges(t: number, ranges: TimeRange[]): boolean {
  return ranges.some((r) => t >= r.start && t < r.end);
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
  timeline,
  blanks,
  playableStart,
  playableEnd,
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

  latestAudioTracksRef.current = audioTracks;
  latestPreviewVolRef.current = previewVolume;
  latestPreviewMutedRef.current = previewMuted;
  inBlankRef.current = inBlank;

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
    const created: HTMLAudioElement[] = [];
    const gains: GainNode[] = [];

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

    (async () => {
      const ctx = getAudioContext();
      const urls = await Promise.all(
        audioPreviewPaths.map(async (p) => {
          try {
            const res = await fetch(mediaUrl(p));
            if (res.ok) {
              const blob = await res.blob();
              const objUrl = URL.createObjectURL(blob);
              blobUrls.push(objUrl);
              return { url: objUrl, isBlob: true };
            }
          } catch {
            // fallback to direct mediaUrl below
          }
          return { url: mediaUrl(p), isBlob: false };
        })
      );

      if (cancelled) {
        blobUrls.forEach((u) => URL.revokeObjectURL(u));
        return;
      }

      const masterVol = computeBoostGain(latestPreviewVolRef.current);
      const pMuted = latestPreviewMutedRef.current;
      const tracks = latestAudioTracksRef.current;

      urls.forEach(({ url, isBlob }, idx) => {
        const el = new Audio(url);
        el.preload = "auto";
        const track = tracks[idx];
        const targetGain =
          pMuted || (track && track.muted) ? 0 : (track ? track.volume : 1) * masterVol;

        if (ctx && isBlob) {
          try {
            const src = ctx.createMediaElementSource(el);
            const gain = ctx.createGain();
            gain.gain.value = targetGain;
            src.connect(gain);
            gain.connect(limiterRef.current ?? ctx.destination);
            gains[idx] = gain;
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

        // Sync with video if user already pressed play while tracks were loading
        const v = videoRef.current;
        if (v) {
          try {
            el.currentTime = v.currentTime;
            if (!v.paused) {
              if (ctx && ctx.state === "suspended") {
                ctx.resume().catch(() => {});
              }
              el.play().catch(() => {});
            }
          } catch {
            // ignore
          }
        }

        created.push(el);
      });

      audioElsRef.current = created;
      trackGainsRef.current = gains;
    })();

    return () => {
      cancelled = true;
      created.forEach((el) => {
        el.pause();
        el.src = "";
      });
      gains.forEach((g) => {
        try {
          g?.disconnect();
        } catch {
          // ignore
        }
      });
      blobUrls.forEach((u) => URL.revokeObjectURL(u));
    };
  }, [audioPreviewPaths, videoPath, getAudioContext]);

  // Apply live mute/volume + editor-only preview volume (0%–500%) without interrupting playback
  // (also silences preview audio while playhead is inside a blank space)
  useEffect(() => {
    const masterVol = computeBoostGain(previewVolume);
    const embedded = audioPreviewPaths.length === 0;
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
  }, [audioTracks, previewVolume, previewMuted, inBlank, audioPreviewPaths.length]);

  const syncAudioTime = useCallback((t: number, play = false) => {
    audioElsRef.current.forEach((a) => {
      try {
        a.currentTime = t;
        if (play) {
          a.play().catch(() => {});
        }
      } catch {
        // Ignore if audio metadata not ready yet
      }
    });
  }, []);

  const seekTo = useCallback(
    (time: number) => {
      const clamped = Math.max(playableStart, Math.min(playableEnd, time));
      const v = videoRef.current;
      if (v) {
        v.currentTime = clamped;
      }
      syncAudioTime(clamped);
      setCurrentTime(clamped);
      setInBlank(isTimeInRanges(clamped, blanks));
    },
    [playableStart, playableEnd, blanks, syncAudioTime]
  );

  const play = useCallback(() => {
    const v = videoRef.current;
    if (!v || !v.paused) return;
    const ctx = audioCtxRef.current;
    if (ctx && ctx.state === "suspended") {
      ctx.resume().catch(() => {});
    }
    if (v.currentTime < playableStart || v.currentTime >= playableEnd - 0.05) {
      seekTo(playableStart);
    }
    v.play().catch(() => {});
    syncAudioTime(v.currentTime, true);
    setPlaying(true);
  }, [seekTo, syncAudioTime, playableStart, playableEnd]);

  const pause = useCallback(() => {
    const v = videoRef.current;
    if (v && !v.paused) {
      v.pause();
    }
    audioElsRef.current.forEach((a) => {
      if (!a.paused) a.pause();
    });
    setPlaying(false);
  }, []);

  const togglePlay = useCallback(() => {
    const v = videoRef.current;
    if (!v) return;
    if (v.paused) {
      play();
    } else {
      pause();
    }
  }, [play, pause]);

  // High-frequency rAF loop: updates playhead, plays smoothly through blank spaces (black frame + silence),
  // skips removed cuts (non-blank gaps), loops at playableEnd, corrects audio drift (>45ms)
  useEffect(() => {
    let rafId = 0;
    const tick = () => {
      const v = videoRef.current;
      if (v) {
        let t = v.currentTime;
        if (!v.paused) {
          // Only skip cuts that are NOT visible blank spaces on the timeline
          const insideBlank = isTimeInRanges(t, blanks);
          if (!insideBlank) {
            const activeCut = timeline.cuts.find(
              (c) => t >= c.start && t < c.end - 0.03 && !isTimeInRanges(t, blanks)
            );
            if (activeCut) {
              // Jump to the next non-cut boundary (which may be a blank or a clip)
              const nextBlankInsideCut = blanks.find(
                (b) => b.start > t && b.start < activeCut.end
              );
              t = nextBlankInsideCut ? nextBlankInsideCut.start : activeCut.end;
              v.currentTime = t;
              syncAudioTime(t);
            }
          }

          // Loop cleanly at playableEnd
          if (t >= playableEnd) {
            t = playableStart;
            v.currentTime = t;
            syncAudioTime(t);
          }

          // Drift correction across independent <audio> tracks
          audioElsRef.current.forEach((a) => {
            if (a.readyState >= 2 && Math.abs(a.currentTime - t) > 0.045) {
              a.currentTime = t;
            }
          });
        }
        const nowBlank = isTimeInRanges(t, blanks);
        if (nowBlank !== inBlankRef.current) {
          inBlankRef.current = nowBlank;
          setInBlank(nowBlank);
        }
        setCurrentTime(t);
      }
      rafId = requestAnimationFrame(tick);
    };
    rafId = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(rafId);
  }, [timeline, blanks, playableStart, playableEnd, syncAudioTime]);

  return {
    videoRef,
    playing,
    currentTime,
    inBlank,
    seekTo,
    play,
    pause,
    togglePlay,
    useEmbeddedAudio: audioPreviewPaths.length === 0,
  };
}
