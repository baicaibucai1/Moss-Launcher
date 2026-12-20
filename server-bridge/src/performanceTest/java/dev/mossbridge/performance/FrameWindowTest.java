package dev.mossbridge.performance;

public final class FrameWindowTest {
    public static void main(String[] args) {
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
    }
}
