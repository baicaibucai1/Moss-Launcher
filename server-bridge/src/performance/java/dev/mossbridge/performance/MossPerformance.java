package dev.mossbridge.performance;

import com.google.gson.JsonObject;
import java.io.IOException;
import java.lang.management.ManagementFactory;
import java.nio.file.*;
import java.time.Instant;
import java.util.concurrent.*;
import java.util.concurrent.atomic.AtomicBoolean;
import net.neoforged.api.distmarker.Dist;
import net.neoforged.fml.common.Mod;
import net.neoforged.fml.loading.FMLEnvironment;
import net.neoforged.neoforge.common.NeoForge;
import net.neoforged.neoforge.event.tick.ServerTickEvent;

@Mod("moss_performance")
public final class MossPerformance {
    private static final AtomicBoolean writing = new AtomicBoolean();
    private static final ExecutorService writer = Executors.newSingleThreadExecutor(r -> {
        Thread t = new Thread(r, "moss-metrics");
        t.setDaemon(true);
        return t;
    });
    private long start, gc, tickStart;
    private volatile long inspectUntil;
    private final TickWindow timings = new TickWindow();
    private int ticks;

    public MossPerformance() {
        if (FMLEnvironment.dist == Dist.CLIENT) ClientMetrics.register();
        else {
            NeoForge.EVENT_BUS.addListener(this::beforeTick);
            NeoForge.EVENT_BUS.addListener(this::serverTick);
        }
    }

    static long gcTime() {
        long sum = 0;
        for (var bean : ManagementFactory.getGarbageCollectorMXBeans())
            sum += Math.max(0, bean.getCollectionTime());
        return sum;
    }

    static JsonObject sample(long gcDelta, long elapsed) {
        var runtime = Runtime.getRuntime();
        var sample = new JsonObject();
        sample.addProperty("updatedAt", Instant.now().getEpochSecond());
        sample.addProperty("intervalMs", elapsed / 1_000_000);
        sample.addProperty("heapMb", (runtime.totalMemory() - runtime.freeMemory()) >> 20);
        sample.addProperty("maxHeapMb", runtime.maxMemory() >> 20);
        sample.addProperty("gcMs", Math.max(0, gcDelta));
        return sample;
    }

    private void beforeTick(ServerTickEvent.Pre event) {
        tickStart = System.nanoTime();
    }

    private void serverTick(ServerTickEvent.Post event) {
        var server = event.getServer();
        long now = System.nanoTime();
        if (start == 0) { start = now; gc = gcTime(); return; }
        ticks++;
        if (tickStart != 0) timings.record(now - tickStart);
        long elapsed = now - start;
        if (elapsed < 10_000_000_000L) return;
        long nextGc = gcTime();
        var data = sample(nextGc - gc, elapsed);
        data.addProperty("tps", ticks * 1_000_000_000.0 / elapsed);
        data.addProperty("mspt", server.getAverageTickTimeNanos() / 1_000_000.0);
        data.addProperty("slowTicks", timings.slow);
        data.addProperty("peakMs", timings.peak / 1_000_000.0);
        timings.reset();
        boolean detailed = Instant.now().getEpochSecond() < inspectUntil;
        data.addProperty("detailed", detailed);
        int entities = 0, chunks = 0;
        int busiest = 0, mostChunks = 0;
        String entityLevel = "", chunkLevel = "";
        boolean truncated = false;
        for (var level : server.getAllLevels()) {
            int loaded = level.getChunkSource().getLoadedChunksCount();
            chunks += loaded;
            if (detailed && loaded > mostChunks) {
                mostChunks = loaded;
                chunkLevel = level.dimension().location().toString();
            }
            int before = entities;
            if (detailed && !truncated) for (var ignored : level.getAllEntities()) {
                if (entities == 20000) { truncated = true; break; }
                entities++;
            }
            if (entities - before > busiest) {
                busiest = entities - before;
                entityLevel = level.dimension().location().toString();
            }
        }
        if (detailed) {
            data.addProperty("entityLevel", entityLevel);
            data.addProperty("levelEntities", busiest);
            data.addProperty("chunkLevel", chunkLevel);
            data.addProperty("levelChunks", mostChunks);
        }
        data.addProperty("entities", entities);
        data.addProperty("truncated", truncated);
        data.addProperty("chunks", chunks);
        Path directory = server.getServerDirectory();
        write(directory.resolve("moss-performance.json"), data, () -> {
            Path request = directory.resolve(".moss-diagnose");
            try {
                long time = Instant.now().getEpochSecond();
                if (Files.isRegularFile(request, LinkOption.NOFOLLOW_LINKS)) {
                    long created = Files.getLastModifiedTime(request, LinkOption.NOFOLLOW_LINKS).toMillis() / 1000;
                    inspectUntil = TickWindow.until(created, time);
                } else inspectUntil = 0;
            } catch (IOException ignored) { inspectUntil = 0; }
        });
        start = now;
        ticks = 0;
        gc = nextGc;
    }

    // Drop samples on a slow disk. No file I/O or unbounded queue on the tick thread.
    static void write(Path target, JsonObject data) {
        write(target, data, null);
    }

    private static void write(Path target, JsonObject data, Runnable after) {
        if (!writing.compareAndSet(false, true)) return;
        writer.execute(() -> {
            Path temp = null;
            try {
                temp = Files.createTempFile(target.toAbsolutePath().getParent(), ".moss-sample-", ".tmp");
                Files.writeString(temp, data.toString());
                Files.move(temp, target, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING);
                if (after != null) after.run();
            } catch (IOException ignored) {
                // Performance sampling is optional, never interrupt gameplay.
            } finally {
                if (temp != null) try { Files.deleteIfExists(temp); } catch (IOException ignored) {}
                writing.set(false);
            }
        });
    }
}
