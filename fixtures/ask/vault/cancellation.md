# Task cancellation

A CancellationToken sends a cooperative cancellation signal. A task must observe
the signal and return; signalling cancellation alone does not wait for it to stop.

Keep the task's JoinHandle and await it to confirm that the task has finished.
