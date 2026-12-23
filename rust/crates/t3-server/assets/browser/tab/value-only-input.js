(target) => {
  // As fill does, a target that is not a control stands for its label's control.
  const element = target.tagName === "INPUT" ? target : target.closest("label")?.control;
  return (
    element?.tagName === "INPUT" &&
    ["color", "date", "datetime-local", "month", "range", "time", "week"].includes(element.type ?? "")
  );
}
