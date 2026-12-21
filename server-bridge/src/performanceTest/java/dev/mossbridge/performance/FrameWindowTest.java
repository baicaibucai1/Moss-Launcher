package dev.mossbridge.performance;

public final class FrameWindowTest {
    public static void main(String[] args) {
        var ticks = new TickWindow();
        ticks.record(50_000_000L);
        ticks.record(70_000_000L);
        ticks.record(51_000_000L);
        if (ticks.slow != 2 || ticks.peak != 70_000_000L) throw new AssertionError("slow ticks");
        ticks.reset();
        if (ticks.slow != 0 || ticks.peak != 0 || TickWindow.until(100, 159) != 160
                || TickWindow.until(100, 160) != 0 || TickWindow.until(200, 150) != 0)
            throw new AssertionError("server diagnostic expiry");
        var scenes = new SceneKey();
        String key = SceneKey.digest("example.invalid", "world", "1920x1080");
        if (key.length() != 64 || key.contains("example") || key.equals(SceneKey.digest("example.invalid", "world", "1280x720")))
            throw new AssertionError("scene isolation");
        scenes.observe(key);
        scenes.observe(key);
        if (!key.equals(scenes.stable()) || SceneKey.limit(key, key, 12, 10) != 10 ||
            SceneKey.limit(key, key, 10, 10) != Integer.MAX_VALUE || SceneKey.limit(key, "", 12, 10) != Integer.MAX_VALUE)
            throw new AssertionError("scene limit");
        scenes.observe("other");
        scenes.observe(key);
        if (!scenes.stable().isEmpty()) throw new AssertionError("mixed scenes");
        FrameWindow frames = new FrameWindow();
        frames.record(0);
        for (int i = 0; i < 198; ++i) frames.record(10_000_000);
        frames.record(40_000_000);
        frames.record(60_000_000);
        if (Math.abs(frames.fps() - 200 / 2.08) > 0.001 || frames.low() != 20)
            throw new AssertionError("incorrect average or worst one percent");
        frames.reset();
        if (frames.fps() != 0 || frames.low() != 0) throw new AssertionError("stale frames");
        frames.record(2_000_000_000L);
        if (frames.fps() != 0.5 || frames.low() != 1) throw new AssertionError("overflow bucket");
        FrameWindow all = new FrameWindow();
        all.merge(frames);
        frames.reset();
        for (int i = 0; i < 199; i++) frames.record(10_000_000L);
        all.merge(frames);
        if (all.stalls() != 1 || all.worstMs() != 2000 || all.p99() != 10 || all.millis() != 3990
            || Math.abs(all.fps() - 200 / 3.99) > .001)
            throw new AssertionError("lost early hitch or averaged windows");
        DistanceGovernor governor = new DistanceGovernor();
        governor.update(60, 12, 12, 38, 15, false);
        governor.pause(false);
        governor.update(60, 12, 12, 38, 15, false);
        governor.update(60, 12, 12, 38, 15, true);
        for (int i = 0; i < 4; i++) governor.update(30, 12, 12, 30, 22, false);
        if (governor.limit != DistanceGovernor.OFF) throw new AssertionError("pause, GC or cap");
        for (int i = 0; i < 2; i++) governor.update(120, 12, 12, 52, 20, false);
        if (governor.limit != 10) throw new AssertionError("sustained poor pacing");
        for (int i = 0; i < 4; i++) governor.update(60, 10, 12, 60, 55, false);
        if (governor.limit != 11) throw new AssertionError("gradual recovery");
        governor.pause(true);
        for (int i = 0; i < 4; i++) governor.update(60, 4, 4, 10, 2, false);
        if (governor.limit != DistanceGovernor.OFF) throw new AssertionError("raised low distance");
    }
}
