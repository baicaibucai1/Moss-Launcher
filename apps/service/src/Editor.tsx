import { useState } from "react";
import { KeyIcon, ServerIcon, TrashIcon } from "../../../src/components/Icons";
import { parseProfile, type Profile } from "./model";

export function Editor({
  initial,
  save,
  remove,
  close,
}: {
  initial: Profile;
  save: (p: Profile) => void;
  remove: () => void;
  close?: () => void;
}) {
  const [draft, set] = useState(initial);
  const [error, setError] = useState("");
  const [confirm, ask] = useState(false);
  const field = (id: keyof Profile, label: string, placeholder = "", maxLength = 128) => (
    <label>
      {label}
      <input
        autoComplete="off"
        spellCheck={false}
        required={id !== "identity"}
        type={id === "port" ? "number" : "text"}
        maxLength={maxLength}
        min={id === "port" ? 1 : undefined}
        max={id === "port" ? 65535 : undefined}
        placeholder={placeholder}
        value={draft[id] || ""}
        onChange={(e) => {
          set({ ...draft, [id]: id === "port" ? Number(e.target.value) : e.target.value });
          ask(false);
          setError("");
        }}
      />
    </label>
  );

  return (
    <form
      onSubmit={(e) => {
        e.preventDefault();
        try {
          save(parseProfile(draft));
        } catch {
          setError("请检查主机、用户名和私钥文件名，两个服务名应不同且以 .service 结尾。");
        }
      }}
    >
      <h1>{initial.id ? "编辑服务器" : "添加服务器"}</h1>
      <p>使用本机 OpenSSH 连接 Linux 服务器。首次连接前，请先在系统终端核对并信任主机指纹。</p>
      <div className="panel form-panel">
        <h2>
          <KeyIcon />
          SSH 连接
        </h2>
        {field("name", "显示名称", "例如，生存服", 36)}
        <div className="pair wide">
          {field("host", "主机名或 IP", "mc.example.com", 253)}
          {field("port", "SSH 端口")}
        </div>
        <div className="pair">
          {field("user", "SSH 用户名", "例如，monitor")}
          {field("identity", "私钥文件名（可选）", "默认密钥或 ssh-agent")}
        </div>
        <small>仅填写用户目录 .ssh 下的文件名，例如 id_ed25519。请勿粘贴私钥内容。</small>
        {draft.user === "root" && (
          <div className="note warn">此账户具有完整权限。长期监测建议改用普通只读账户。</div>
        )}
        <h2>
          <ServerIcon />
          服务名称
        </h2>
        <div className="pair">
          {field("game", "Minecraft")}
          {field("update", "Moss Server")}
        </div>
        <small>填写 systemd 单元名。未安装的服务不影响系统资源采样。</small>
        <h2><KeyIcon />Minecraft RCON</h2>
        {field("rconPort", "RCON 端口", "25575")}
        <small>默认 25575。RCON 密码只在控制台当前页面内存中输入，不会保存到此配置。</small>
      </div>
      {error && <p role="alert">{error}</p>}
      {confirm ? (
        <div className="actions">
          <span>仅移除本机记录，远端不受影响。</span>
          <button type="button" onClick={() => ask(false)}>
            取消
          </button>
          <button type="button" className="danger" onClick={remove}>
            确认移除
          </button>
        </div>
      ) : (
        <div className="actions">
          {initial.id && (
            <button type="button" className="danger link" onClick={() => ask(true)}>
              <TrashIcon />
              移除
            </button>
          )}
          <span />
          {close && (
            <button type="button" onClick={close}>
              取消
            </button>
          )}
          <button type="submit" className="primary">
            保存并连接
          </button>
        </div>
      )}
    </form>
  );
}
