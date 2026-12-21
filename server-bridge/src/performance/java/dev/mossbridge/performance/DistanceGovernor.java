package dev.mossbridge.performance;

// A cap only: never rewrite Options or raise a user's/server's lower distance.
final class DistanceGovernor {
    static final int OFF = Integer.MAX_VALUE;
    private int slow, fast, cooldown;
    int limit = OFF;
    int reductions, recoveries;

    void pause(boolean leftWorld) {
        slow = fast = 0;
        if (leftWorld) { limit = OFF; cooldown = 0; }
    }

    void update(int cap, int current, int configured, double fps, double low, boolean gcBound) {
        int target = cap <= 0 ? 60 : Math.min(60, cap);
        if (cooldown > 0) { cooldown--; return; }
        if (gcBound) { slow = fast = 0; return; }
        boolean under = fps < target * 0.72 || (fps < target * 0.93 && low < target * 0.45);
        slow = under ? slow + 1 : 0;
        fast = fps >= target * 0.95 && low >= target * 0.65 ? fast + 1 : 0;
        if (slow >= 2 && current > 5) {
            limit = Math.max(5, current - 2);
            reductions++;
        } else if (fast >= 3 && limit != OFF) {
            limit = limit + 1 >= configured ? OFF : limit + 1;
            recoveries++;
        } else return;
        slow = fast = 0;
        cooldown = 1;
    }
}
