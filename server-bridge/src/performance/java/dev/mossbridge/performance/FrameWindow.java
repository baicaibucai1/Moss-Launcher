package dev.mossbridge.performance;

import java.util.Arrays;

// Histogram in 0.1 ms buckets, last bucket collects stalls over 1 second.
final class FrameWindow {
    private final int[] histogram = new int[10001];
    private int count;
    private long duration;
    private long worst;
    private int stalls;

    void record(long nanos) {
        if (nanos <= 0) return;
        histogram[(int) Math.min(10000, Math.max(1, (nanos + 50000) / 100000))]++;
        duration += nanos;
        count++;
        worst = Math.max(worst, nanos);
        if (nanos >= 100_000_000L) stalls++;
    }

    // Merge completed windows only. Never average per-window percentiles.
    void merge(FrameWindow other) {
        count += other.count;
        duration += other.duration;
        stalls += other.stalls;
        worst = Math.max(worst, other.worst);
        for (int i = 1; i < histogram.length; i++) histogram[i] += other.histogram[i];
    }
    double p99() {
        int skip = count / 100;
        for (int i = histogram.length - 1; i > 0; i--) {
            skip -= histogram[i];
            if (skip < 0) return i / 10.0;
        }
        return 0;
    }
    double worstMs() { return worst / 1_000_000.0; }
    int stalls() { return stalls; }
    int count() { return count; }
    long millis() { return duration / 1_000_000; }
    double fps() { return duration == 0 ? 0 : count * 1e9 / duration; }
    double low() {
        int target = (count + 99) / 100;
        long sum = 0;
        int remaining = target;
        for (int i = histogram.length - 1; remaining > 0 && i > 0; --i) {
            int use = Math.min(remaining, histogram[i]);
            sum += (long) use * i;
            remaining -= use;
        }
        return sum == 0 ? 0 : target * 10000.0 / sum;
    }
    void reset() { Arrays.fill(histogram, 0); count = stalls = 0; duration = worst = 0; }
}
