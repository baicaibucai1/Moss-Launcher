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
    private long start, gc;
    private int ticks;

    public MossPerformance() {
        if (FMLEnvironment.dist == Dist.CLIENT) ClientMetrics.register();
        else NeoForge.EVENT_BUS.addListener(this::serverTick);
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

    private void serverTick(ServerTickEvent.Post event) {
        var server = event.getServer();
        long now = System.nanoTime();
        if (start == 0) { start = now; gc = gcTime(); return; }
        ticks++;
        long elapsed = now - start;
        if (elapsed < 10_000_000_000L) return;
        long nextGc = gcTime();
        var data = sample(nextGc - gc, elapsed);
        data.addProperty("tps", ticks * 1_000_000_000.0 / elapsed);
        data.addProperty("mspt", server.getAverageTickTimeNanos() / 1_000_000.0);
        int entities = 0, chunks = 0;
        boolean truncated = false;
        for (var level : server.getAllLevels()) {
            chunks += level.getChunkSource().getLoadedChunksCount();
            if (!truncated) for (var ignored : level.getAllEntities()) {
                if (entities == 20000) { truncated = true; break; }
                entities++;
            }
        }
        data.addProperty("entities", entities);
        data.addProperty("truncated", truncated);
        data.addProperty("chunks", chunks);
        write(server.getServerDirectory().resolve("moss-performance.json"), data);
        start = now;
        ticks = 0;
        gc = nextGc;
    }

    // Drop samples on a slow disk. No file I/O or unbounded queue on the tick thread.
    static void write(Path target, JsonObject data) {
        if (!writing.compareAndSet(false, true)) return;
        writer.execute(() -> {
            Path temp = null;
            try {
                temp = Files.createTempFile(target.toAbsolutePath().getParent(), ".moss-sample-", ".tmp");
                Files.writeString(temp, data.toString());
                Files.move(temp, target, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING);
            } catch (IOException ignored) {
                // Performance sampling is optional, never interrupt gameplay.
            } finally {
                if (temp != null) try { Files.deleteIfExists(temp); } catch (IOException ignored) {}
                writing.set(false);
            }
        });
    }
}
