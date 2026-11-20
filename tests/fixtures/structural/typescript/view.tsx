import Card from "./card";
import { Circle, Badge as Tag } from "./shapes";

export function View(props: { shape: Circle }) {
  const label = props.shape.area().toFixed(2);
  return (
    <Card.Body>
      <div className="shape">{format(label)}</div>
      <Tag value={1} />
      <_Hidden />
    </Card.Body>
  );
}

const format = (text: string) => text.trim();
