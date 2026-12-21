package dev.mossbridge.performance;

final class TickWindow {
    int slow;
    long peak;

    void record(long nanos) {
        if (nanos > 50_000_000L) slow++;
        peak = Math.max(peak, nanos);
    }

    void reset() {
        slow = 0;
        peak = 0;
    }

    static long until(long created, long now) {
        return created <= now && created > now - 60 ? created + 60 : 0;
    }
}
