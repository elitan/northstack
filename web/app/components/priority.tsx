import type { NotePriority } from "northstack";
import { Select } from "@/components/ui/select";

// Typed against the generated enum (CHECK (priority IN (...))): adding a value
// in a migration makes this object incomplete, and `just check` fails until it
// is handled here.
const LABELS: Record<NotePriority, string> = {
  low: "Low",
  normal: "Normal",
  high: "High",
};

export function PrioritySelect({ value, onChange }: { value: NotePriority; onChange: (p: NotePriority) => void }) {
  return (
    <Select value={value} onChange={(e) => onChange(e.target.value as NotePriority)} aria-label="Priority">
      {(Object.keys(LABELS) as NotePriority[]).map((p) => (
        <option key={p} value={p}>
          {LABELS[p]}
        </option>
      ))}
    </Select>
  );
}
