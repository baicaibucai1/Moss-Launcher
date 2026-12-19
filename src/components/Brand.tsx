import mark from "../assets/mark.svg";
import wordmark from "../assets/wordmark.svg";

export function Brand() {
  return (
    <span className="brand">
      <img className="brand-mark" src={mark} alt="" draggable={false} />
      <img className="brand-word" src={wordmark} alt="Moss" draggable={false} />
    </span>
  );
}
