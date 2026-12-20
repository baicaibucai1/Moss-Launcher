package dev.mossbridge.performance;

import java.util.Arrays;

// Histogram in 0.1 ms buckets, last bucket collects stalls over 1 second.
final class FrameWindow {
    private final int[] histogram = new int[10001];
    private int count;
    private long duration;

    void record(long nanos) {
        if (nanos <= 0) return;
        histogram[(int) Math.min(10000, Math.max(1, (nanos + 50000) / 100000))]++;
        duration += nanos;
        count++;
    }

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
    void reset() { Arrays.fill(histogram, 0); count = 0; duration = 0; }
}
