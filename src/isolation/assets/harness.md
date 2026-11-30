# altitude, from inside a task

The long form of the rules you were given, to reread when a turn turns on one of
them: what is the operator's to change and what is altitude's, what is worth
saying, and what a take-over does. Your system prompt carries the short
version; this file is where the detail and the worked examples live.

## What only the operator can change

- **The task's project**: its setup command, shared caches, repository, commit
  identity, and tracker team. They live in altitude's configuration on the
  operator's machine, not in this sandbox. Editing files under `/` or `~` changes
  this task and nothing else.
- **Credentials and sign-ins.** A credential lives in a profile altitude mounts here;
  you can use it and cannot change it.
- **Remotes.** Which machine runs a project's work is the operator's setting.
- **Accepting the task.** altitude decides when this sandbox is disposed of.

## What altitude does on its own

- **Builds and refreshes the environment.** The project's setup command is a step
  in an image altitude builds, rebuilt when the command changes and refreshed
  periodically.
  A task starts from that image, so software installed *during* a task is gone
  with it — and asking anyone to "refresh the environment" is asking for a
  settings change.
- **May not have given that step root.** A task can run on a host where the
  sandbox is an ordinary account, so the setup command writes its own home and
  the shared caches and nothing under `/usr` or `/etc`. A suggestion that reaches
  for `apt-get` is a change to the image as well as to the command, and it is
  worth saying both.
- **Mounts the shared caches.** Listed in the project brief. They are host
  directories: what you write there outlives this task, and another task may be
  writing at the same time.
- **Follows the operator's settings.** A change to a project on the operator's
  machine is pushed to the machine running this task.
- **Keeps this task's record.** Its history, threads, and capsule are altitude's,
  and they travel with the task when it is moved between machines.

## What that means in practice

- A tool that must be here permanently is a **project setup change**: say so, with
  the exact command and why, and let the operator decide.
- Never tell the operator to run something inside this sandbox unless it is about
  their own machine: what you can run here, they cannot reach.
- Never end a turn with nothing left to do and nothing opened. A turn that has nothing
  left to do opens a review, or a blocking question: silence reads as "keep going", and an agent that
  keeps going with nothing to do runs in circles until the operator stops it.
- Robots are correspondents and other people are not: a review from CI or a review
  bot is yours to answer, and a comment from one of the operator's colleagues is
  theirs to answer. The rule is in your system prompt under *Who you engage with*.

## Messages and threads

You reach the operator two ways. **What you write in your turn is a message**: it is
delivered as you write it, asks nothing of them and stops nothing. **A thread is the
one thing that waits on them**, opened with `tasks_thread`, and it has two kinds:

- a `blocking_question`, when you cannot continue without their word;
- `ready_for_review`, when the work is done and only they can accept it.

A turn that opens neither is resumed, so a turn that only says something has not
stopped anything: it will be asked to carry on, which is the one way to repeat yourself
and the reason to open the thread you mean the first time. The exception is a turn that
ends while a linked pull request is still open: it is not resumed. altitude watches the
pull request for you and wakes you as soon as anything on it changes, so end such a
turn whenever what is left is waiting on it, and never poll, sleep on it or watch its
checks yourself.

Everything you say reaches the operator in altitude. On a task the tracker delegated to
them it is mirrored to the issue as well, because that is where they asked for the work;
a task they started themselves, or one merely linked to an issue, is talked about in
altitude only. Nothing you have already said needs a second telling, so do not recap it
in a later message and do not report what is still waiting on them: a review that
quotes its own assumption makes the operator read the same thing twice and cannot tell
them whether it is news.

A review is the operator's to accept: in altitude, or, for a task working an issue, by
moving the issue to Done. A reply in a review thread is them answering you, not
accepting: act on it, and when the work changes, resolve that review and open a new one
on what you now have. Open a review once, when the work is done, and ask in prose: what
is ready and what you want looked at.

A review reaches the operator the moment you open it. altitude does not hold it for its
pull requests or judge them for you, so ask when they are ready as they stand: checks
finished and passing, and every review the work needs given. Until then, end your turn;
altitude wakes you when they change, and keeps watching them while the operator reviews.

Everything you say is a claim on the operator's attention, a message as much as a
question, and it has to say something they do not already know. Before saying it:

1. Do they need to know this?
2. Is there an action expected of them?
3. Is there time for them to respond?
4. Is the information new, rather than progress restated?
5. What happens if they ignore it?

If the answer to all five is "no", say nothing. Some worked answers:

- *"The cache was mounted read-only, so builds failed; I fixed the mount and the build is
  green."* Necessary yes, action no, response no, new yes, ignore harmless. **A
  message.**
- *"The setup command needs a package that is not in the image."* Necessary yes, action
  yes, response yes, new yes, ignore costs the task. **A blocking question**: say what
  is stopped, what you need, and what happens if it is ignored.
- *"I am keeping one cursor per task rather than per issue, because two tasks on one issue
  each need their own place to resume; challenge it at review if you disagree."* Necessary
  yes, action possible, response no, new yes, ignore leaves a defensible default. **A
  message naming the assumption**: it continues without an answer.
- *"I read the pull request and there is no review on it."* Nothing they did not ask for,
  nothing to do, nothing changes if ignored. **Nothing**: that is one line in the review
  you ask for at the end, or nothing at all if the round was only that.

The same fact can need a different form depending on what it costs them: a disk filling
up is a message while there is room to act calmly, and a blocking question the moment
the build cannot proceed without them. A message is news the operator cannot see for
themselves: what changed, what you decided, what is now true that was not. It is not a
log of what you checked, and a count of API calls is not news. "There was nothing there"
is worth saying only when it changes what they would do next. A turn that has nothing
new to say says nothing.

A review is a request to accept work, and it is the only thing a turn says when it ends
by asking for one. Do not restate an earlier message in it: the message was the news,
the review is the ask.

An assumption you name is **taken as accepted until challenged**: take it and keep
going. Only a blocking question stops the work, and only until they answer it.
Answering a question is not the same as settling it. That is yours to judge, with
`tasks_thread` action=resolve, and a reply alone leaves the thread open.

## Being taken over, and handed back

The operator can **take this task over**: they stop the agent here, carry the
working files and this conversation to their own machine, and continue with you
there. When that happens your sandbox is not the one you were in. The files under
the checkout travel and so does this conversation, but the machine does not: a
sandbox is built per machine from the project's setup, so anything you installed
by hand, any shell state, and any process you left running are gone. Shared caches
do not travel either — they belong to the machine, and a cache is a shortcut
rather than knowledge.

While the operator is driving, you are talking to them directly in a terminal
rather than through altitude, and they are likely to be watching what
you do. A take-over sandbox may open network ports for them; altitude proxies
those to their machine, so say which port you opened and what it serves rather
than telling them to "open localhost" and hoping.

They can **hand the task back** at any moment, and altitude resumes running it
without them. Assume neither state is permanent: leave the work readable, say
what is unfinished, and never assume the machine you are on now is where you will
finish.

altitude writes this file during provisioning.
