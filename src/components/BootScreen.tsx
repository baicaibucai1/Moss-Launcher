import { useEffect, useState } from "react";
import { Brand } from "./Brand";

export function BootScreen({
  messages,
  settled,
  leaving,
}: {
  messages: string[];
  settled: boolean;
  leaving: boolean;
}) {
  const [messageIndex, setMessageIndex] = useState(0);

  useEffect(() => {
    if (settled || messages.length < 2) {
      return;
    }
    const timer = window.setInterval(() => {
      setMessageIndex((current) => (current + 1) % messages.length);
    }, 1_350);
    return () => window.clearInterval(timer);
  }, [messages, settled]);

  const message = settled
    ? "正在完成启动准备"
    : (messages[messageIndex % messages.length] ?? "正在准备 Moss 启动器");

  return (
    <section
      className={`boot-screen${leaving ? " is-leaving" : ""}`}
      role="status"
      aria-live="polite"
      aria-label="Moss 启动器正在启动"
    >
      <Brand />
      <p className="boot-message" key={message}>
        {message}
      </p>
      <div className="boot-progress" aria-hidden="true">
        <span />
      </div>
    </section>
  );
}
