--  SPARK-verified core invariants for Camunda 8 Orchestration Cluster Ada SDK.
--
--  Every subprogram in this package is proved with GNATprove (--level=2) to be
--  free of runtime errors (overflow, range, division-by-zero) and to satisfy
--  its formal functional contracts:
--
--    1. Worker_Slot_State: In-flight job slot accounting (prevents the
--       classic poller stall / underflow / over-activation bugs).
--    2. Backpressure_State: AIMD concurrency-limit controller (proportional
--       increase on healthy completions, gentle x0.9 decrease on 429/503,
--       always clamped within [Min_Limit, Max_Limit]; optional observe-only).
--    3. Step: per-call retry decision (ordinary calls and job commands).
--       Overflow-free backoff bounded to [Base_Ms, Max_Delay_Ms]. A Retry
--       never overflows Attempt_Count.
--    4. Lease_Status: Complete / Fail / Throw may settle a job only while its
--       lease is Held; a Lost or already Settled lease never settles.
--    5. RPC_Kind gate: only Activate is gated on AIMD Current_Limit;
--       Complete / Fail / Throw are never gated (no settle-path deadlock).
--    6. Handler_Permit_State: bounded handler-execution permits, kept
--       separate from activation slots so maxJobs is never double-counted.
--    7. Wake_Poller: Release_Slots reports when freeing slots on a saturated,
--       running worker must wake the poller immediately.
--    8. Http_Gate_State: the JS-shaped HTTP permit bouncer (Unlimited |
--       Capped). Independent of worker slots. Waiter queues and jitter
--       draws stay in the language adapter.
--    9. Decide_Handler: which command the harness sends after the user
--       handler returns or raises. One command, or none. A raise is a
--       fail, never a BPMN error. Exception identity, the ledger store,
--       HTTP and variable JSON stay in the adapter.
--   10. Command_Settle: one job command (complete / fail / throw) from
--       send to confirmed outcome, identical for REST and Falcon. The
--       slot is released exactly once, on entering a final state; only
--       Confirmed counts as a completion; a sent command is never sent
--       again on either transport; a late ack after Unknown is a no-op.

package Camunda_Contract with
  SPARK_Mode => On
is
   subtype Positive_Ms is Natural range 1 .. 600_000;
   subtype Attempt_Count is Positive range 1 .. 100;
   subtype Slot_Count is Natural range 0 .. 10_000;
   subtype Positive_Slots is Slot_Count range 1 .. 10_000;

   --  ─── 1. Job Worker In-Flight Slot Accounting ─────────────────────────────
   --
   --  Guarantees:
   --    * In_Flight is ALWAYS in 0 .. Capacity
   --    * Requested_Batch_Size never asks the broker for more jobs than free slots
   --    * Releasing a job can NEVER underflow In_Flight
   --    * Over-activating (e.g. broker bug returning > requested) saturates safely
   --      at Capacity rather than overflowing or corrupting accounting
   --    * Drained is true iff Stopped and In_Flight = 0
   --
   --  Activation slots vs handler slots: In_Flight counts ACTIVATION slots,
   --  i.e. jobs activated from the broker whose lease has not yet been
   --  settled (Complete/Fail/Throw) or lost. It is the ONLY counter that
   --  Requested_Batch_Size reads, and Capacity is the worker's maxJobs.
   --  Handler-execution concurrency is a separate, independent bound
   --  (Handler_Permit_State below) that Requested_Batch_Size never reads;
   --  a port MUST NOT subtract busy handlers from maxJobs a second time, or
   --  a worker whose handlers are all busy would request 0 forever.

   type Worker_Slot_State is record
      Capacity  : Positive_Slots := 32;
      In_Flight : Slot_Count     := 0;
      Stopped   : Boolean        := False;
   end record
     with Dynamic_Predicate => Worker_Slot_State.In_Flight <= Worker_Slot_State.Capacity;

   function Make_Slot_State (Capacity : Positive_Slots) return Worker_Slot_State
     with Post => Make_Slot_State'Result.Capacity = Capacity
                  and then Make_Slot_State'Result.In_Flight = 0
                  and then not Make_Slot_State'Result.Stopped;

   function Free_Slots (S : Worker_Slot_State) return Slot_Count
     with Post => Free_Slots'Result = S.Capacity - S.In_Flight
                  and then Free_Slots'Result <= S.Capacity;

   function Requested_Batch_Size
     (S          : Worker_Slot_State;
      Permitted  : Positive_Slots) return Slot_Count
     with Post =>
       (if S.Stopped then Requested_Batch_Size'Result = 0
        else Requested_Batch_Size'Result
               = Natural'Min (S.Capacity - S.In_Flight, Permitted)
             and then Requested_Batch_Size'Result <= Free_Slots (S)
             and then Requested_Batch_Size'Result <= Permitted
             and then S.In_Flight + Requested_Batch_Size'Result <= S.Capacity);

   procedure Reserve_Slots
     (S     : in out Worker_Slot_State;
      Count : Slot_Count;
      Taken : out Slot_Count)
     with Post =>
       Taken <= Count
       and then S.Capacity = S'Old.Capacity
       and then S.Stopped = S'Old.Stopped
       and then (if S'Old.Stopped then
                   Taken = 0 and then S.In_Flight = S'Old.In_Flight
                 else
                   Taken = Natural'Min (Count, S'Old.Capacity - S'Old.In_Flight)
                   and then S.In_Flight = S'Old.In_Flight + Taken
                   and then S.In_Flight <= S.Capacity);

   procedure Release_Slots
     (S     : in out Worker_Slot_State;
      Count : Slot_Count)
     with Post =>
       S.Capacity = S'Old.Capacity
       and then S.Stopped = S'Old.Stopped
       and then (if Count >= S'Old.In_Flight then
                   S.In_Flight = 0
                 else
                   S.In_Flight = S'Old.In_Flight - Count);

   --  Same as Release_Slots, plus Wake_Poller: True exactly when the worker
   --  is running, was saturated before the release and now has a free slot.
   --  A port MUST then wake its poller immediately instead of sleeping out
   --  pollInterval (camunda/orchestration-cluster-api-go#234).
   procedure Release_Slots
     (S           : in out Worker_Slot_State;
      Count       : Slot_Count;
      Wake_Poller : out Boolean)
     with Post =>
       S.Capacity = S'Old.Capacity
       and then S.Stopped = S'Old.Stopped
       and then (if Count >= S'Old.In_Flight then
                   S.In_Flight = 0
                 else
                   S.In_Flight = S'Old.In_Flight - Count)
       and then Wake_Poller =
         ((not S.Stopped)
          and then S'Old.In_Flight = S'Old.Capacity
          and then S.In_Flight < S.Capacity);

   procedure Mark_Stopped (S : in out Worker_Slot_State)
     with Post =>
       S.Stopped
       and then S.Capacity = S'Old.Capacity
       and then S.In_Flight = S'Old.In_Flight;

   function Is_Drained (S : Worker_Slot_State) return Boolean
     with Post => Is_Drained'Result = (S.Stopped and then S.In_Flight = 0);

   --  ─── 2. Adaptive AIMD Backpressure Controller ────────────────────────────
   --
   --  Tuned for Camunda 8, where 429 / 503 is a routine flow signal (one per
   --  ~8-16 activations at saturation), not an overload alarm. A single
   --  signal must not collapse the limit, so
   --  (https://github.com/camunda/orchestration-cluster-api-ada/issues/32):
   --
   --  Guarantees:
   --    * Current_Limit ALWAYS stays within [Min_Limit, Max_Limit]
   --    * On_Backpressure (429 / 503) decreases Current_Limit by ~10 %
   --      (min (Current_Limit - 1, round (Current_Limit * 9 / 10)), clamped
   --      at Min_Limit). It does NOT
   --      reset Healthy_Streak: sporadic backpressure interleaved with healthy
   --      calls keeps recovering; only sustained backpressure (no healthy
   --      calls in between) drives the limit down geometrically.
   --    * On_Healthy increments Healthy_Streak; every Recovery_Window healthy
   --      calls it increases Current_Limit proportionally, by
   --      ceil (Max_Limit / 4) (clamped at Max_Limit); a step tied to the
   --      current limit let integer rounding trap it in low-limit cycles
   --    * The activation floor should be a fraction of capacity:
   --      Activation_Floor (Capacity) = max (1, Capacity / 4)
   --    * Observe_Only (LEGACY profile): backpressure is observed but never
   --      lowers the limit; Current_Limit stays at Max_Limit
   --    * Steady 1-in-10 backpressure keeps Current_Limit >= Max_Limit / 2
   --      (for Max_Limit >= 5), also after a sustained burst and at small
   --      capacity (golden traces "steady-one-in-ten-holds-half-capacity",
   --      "burst-then-routine-recovers-half-capacity",
   --      "small-capacity-routine-holds-half-capacity")

   subtype Recovery_Threshold is Positive range 1 .. 10_000;

   type Backpressure_State is record
      Min_Limit       : Positive_Slots     := 8;
      Max_Limit       : Positive_Slots     := 32;
      Current_Limit   : Positive_Slots     := 32;
      Healthy_Streak  : Natural            := 0;
      Recovery_Window : Recovery_Threshold := 16;
      Observe_Only    : Boolean            := False;
   end record
     with Dynamic_Predicate =>
       Backpressure_State.Min_Limit <= Backpressure_State.Current_Limit
       and then Backpressure_State.Current_Limit <= Backpressure_State.Max_Limit
       and then Backpressure_State.Healthy_Streak < Backpressure_State.Recovery_Window
       and then (if Backpressure_State.Observe_Only
                 then Backpressure_State.Current_Limit = Backpressure_State.Max_Limit);

   function Activation_Floor (Capacity : Positive_Slots) return Positive_Slots
     with Post => Activation_Floor'Result =
                    (if Capacity / 4 < 1 then 1 else Capacity / 4)
                  and then Activation_Floor'Result <= Capacity;

   function Make_Backpressure
     (Min_Limit       : Positive_Slots := 8;
      Max_Limit       : Positive_Slots := 32;
      Recovery_Window : Recovery_Threshold := 16;
      Observe_Only    : Boolean := False) return Backpressure_State
     with Pre  => Min_Limit <= Max_Limit,
          Post => Make_Backpressure'Result.Min_Limit = Min_Limit
                  and then Make_Backpressure'Result.Max_Limit = Max_Limit
                  and then Make_Backpressure'Result.Current_Limit = Max_Limit
                  and then Make_Backpressure'Result.Healthy_Streak = 0
                  and then Make_Backpressure'Result.Recovery_Window = Recovery_Window
                  and then Make_Backpressure'Result.Observe_Only = Observe_Only;

   procedure On_Backpressure (B : in out Backpressure_State)
     with Post =>
       B.Min_Limit = B'Old.Min_Limit
       and then B.Max_Limit = B'Old.Max_Limit
       and then B.Recovery_Window = B'Old.Recovery_Window
       and then B.Observe_Only = B'Old.Observe_Only
       and then B.Healthy_Streak = B'Old.Healthy_Streak
       and then B.Current_Limit =
         (if B.Observe_Only then B'Old.Current_Limit
          elsif Natural'Min (B'Old.Current_Limit - 1,
                             (B'Old.Current_Limit * 9 + 5) / 10) < B.Min_Limit
          then B.Min_Limit
          else Natural'Min (B'Old.Current_Limit - 1,
                            (B'Old.Current_Limit * 9 + 5) / 10));

   procedure On_Healthy (B : in out Backpressure_State)
     with Post =>
       B.Min_Limit = B'Old.Min_Limit
       and then B.Max_Limit = B'Old.Max_Limit
       and then B.Recovery_Window = B'Old.Recovery_Window
       and then B.Observe_Only = B'Old.Observe_Only
       and then B.Current_Limit >= B'Old.Current_Limit
       and then B.Current_Limit <= B.Max_Limit;

   --  ─── 3. HTTP Retry & Backoff ─────────────────────────────────────────────

   function Is_Retryable_Status (Status : Integer) return Boolean
     with Post =>
       Is_Retryable_Status'Result =
         (Status = 0 or else Status = 429 or else Status = 502
          or else Status = 503 or else Status = 504);

   function Is_Backpressure_Status (Status : Integer) return Boolean
     with Post =>
       Is_Backpressure_Status'Result = (Status = 429 or else Status = 503);

   --  Job commands (completeJob / failJob / throwJobError) are NOT idempotent:
   --  a command that was applied but whose response was lost is answered with
   --  404 on retry.  They are retried ONLY when the server said the command
   --  was not applied (429 / 503) or the transport failed BEFORE the request
   --  was sent (Status = 0 and not Request_Sent: connect refused / DNS / TLS
   --  handshake).  504, 502, 500, read timeouts and resets after send leave
   --  the outcome UNKNOWN: never retried, and no follow-up failJob is sent.
   --  (camunda/orchestration-cluster-api-ada#15)

   function Is_Job_Command_Retryable
     (Status : Integer; Request_Sent : Boolean) return Boolean
     with Post =>
       Is_Job_Command_Retryable'Result =
         (Status = 429 or else Status = 503
          or else (Status = 0 and then not Request_Sent));

   --  True when a job command failed and the server may nevertheless have
   --  applied it (a non-2xx, non-4xx, non-429/503 status, or a transport
   --  error after the request was sent).
   function Is_Job_Command_Outcome_Unknown
     (Status : Integer; Request_Sent : Boolean) return Boolean
     with Post =>
       Is_Job_Command_Outcome_Unknown'Result =
         ((Status = 0 and then Request_Sent)
          or else (Status >= 500 and then Status /= 503));

   --  libcurl CURLcode values that guarantee the request never left the
   --  client: -1 submission refused (never handed to curl), 2 FAILED_INIT
   --  (local setup failure), 1 UNSUPPORTED_PROTOCOL, 3 URL_MALFORMAT, 5 COULDNT_RESOLVE_PROXY,
   --  6 COULDNT_RESOLVE_HOST, 7 COULDNT_CONNECT, 35 SSL_CONNECT_ERROR,
   --  60 PEER_FAILED_VERIFICATION.  Anything else (e.g. 28 timeout,
   --  52 empty reply, 55/56 send/recv error) counts as possibly sent.
   function Is_Pre_Send_Curl_Error (Curl_Rc : Integer) return Boolean
     with Post =>
       Is_Pre_Send_Curl_Error'Result =
         (Curl_Rc = -1 or else Curl_Rc = 1 or else Curl_Rc = 2 or else Curl_Rc = 3 or else Curl_Rc = 5
          or else Curl_Rc = 6 or else Curl_Rc = 7 or else Curl_Rc = 35
          or else Curl_Rc = 60);

   function Retry_Delay_Ms
     (Attempt      : Attempt_Count;
      Base_Ms      : Positive_Ms;
      Max_Delay_Ms : Positive_Ms) return Positive_Ms
     with Pre  => Base_Ms <= Max_Delay_Ms,
          Post => Retry_Delay_Ms'Result >= Base_Ms
                  and then Retry_Delay_Ms'Result <= Max_Delay_Ms;

   --  Per-call retry. The attempt lives in the caller; this function does
   --  not sleep, open a connection, or raise. Two classes, one decision:
   --
   --  Ordinary (create, activate, deploy, search): retry status 0, 429, 502,
   --  503, 504 until Max_Attempts. Request_Sent, Command, Fenced,
   --  Saw_Unknown and Within_Cutoff are ignored.
   --
   --  Job_Command (complete / fail / throw), amending #15 with #21:
   --  retry a not-applied status (429, 503, pre-send transport) always, and
   --  an unknown outcome (500, 502, 504, post-send transport) when Command
   --  is Complete, or the command is Fenced, or Within_Cutoff is True.
   --  Within_Cutoff is the adapter's "next send is still before
   --  deadline - margin" bit; the clock stays outside. A 404, or a fenced
   --  409, on Attempt > 1 is Done (the first attempt landed, or the lease
   --  was superseded). A 404 on Attempt = 1 is Not_Found. Jitter and the
   --  post-delay lease recheck stay in the adapter.
   --
   --  Saw_Unknown is the flag from earlier attempts, before this response.

   type Call_Class is (Ordinary, Job);

   type Retry_Command is (Complete, Fail, Throw);

   type Retry_Action is (Done, Retry, Give_Up);

   type Give_Up_Reason is (None, Exhausted, Outcome_Unknown, Not_Found, Terminal);

   subtype Backoff_Ms is Natural range 0 .. 600_000;

   type Retry_Decision is record
      Action       : Retry_Action := Done;
      Reason       : Give_Up_Reason := None;
      Delay_Ms     : Backoff_Ms := 0;
      Next_Attempt : Attempt_Count := 1;
   end record;

   function Step
     (Class         : Call_Class;
      Attempt       : Attempt_Count;
      Status        : Integer;
      Request_Sent  : Boolean;
      Max_Attempts  : Attempt_Count;
      Base_Ms       : Positive_Ms;
      Max_Delay_Ms  : Positive_Ms;
      Command       : Retry_Command := Retry_Command'(Complete);
      Fenced        : Boolean := False;
      Saw_Unknown   : Boolean := False;
      Within_Cutoff : Boolean := False) return Retry_Decision
   with
     Pre  => Base_Ms <= Max_Delay_Ms,
     Post =>
       (if Step'Result.Action = Retry then
          Attempt < Max_Attempts
          and then Step'Result.Next_Attempt = Attempt + 1
          and then Step'Result.Reason = None
          and then Step'Result.Delay_Ms >= Base_Ms
          and then Step'Result.Delay_Ms <= Max_Delay_Ms
        else
          Step'Result.Next_Attempt = Attempt
          and then Step'Result.Delay_Ms = 0
          and then (if Step'Result.Action = Give_Up then
                      Step'Result.Reason /= None
                    else
                      Step'Result.Reason = None))
       and then (if Status in 200 .. 299 then
                   Step'Result.Action = Done)
       and then (if Class = Job and then Status = 404
                   and then Attempt = 1
                 then
                   Step'Result.Action = Give_Up
                   and then Step'Result.Reason = Not_Found)
       and then (if Class = Job and then Status = 404
                   and then Attempt > 1
                 then
                   Step'Result.Action = Done)
       and then (if Class = Job
                   and then Is_Job_Command_Outcome_Unknown (Status, Request_Sent)
                   and then Command /= Retry_Command'(Complete)
                   and then not Fenced
                   and then not Within_Cutoff
                 then
                   Step'Result.Action /= Retry)
       and then (if Class = Ordinary and then Status = 504 then
                   (if Attempt < Max_Attempts then
                      Step'Result.Action = Retry
                    else
                      Step'Result.Action = Give_Up
                      and then Step'Result.Reason = Exhausted));

   --  ─── 4. Job Lease State ──────────────────────────────────────────────────
   --
   --  Held    : the job is activated and its lease (deadline) is valid.
   --  Lost    : the lease timed out / job was reassigned; MUST NOT settle.
   --  Settled : Complete / Fail / Throw already succeeded; MUST NOT settle again.

   type Lease_Status is (Held, Lost, Settled);

   type Settle_Kind is (Complete, Fail, Throw);

   function May_Settle (L : Lease_Status) return Boolean
     with Post => May_Settle'Result = (L = Held);

   --  Attempt to settle a job with Kind. Permitted iff the lease was Held;
   --  then the lease becomes Settled. Otherwise the lease is unchanged.
   procedure Settle
     (L         : in out Lease_Status;
      Kind      : Settle_Kind;
      Permitted : out Boolean)
     with Post =>
       Permitted = (L'Old = Held)
       and then (if Permitted then L = Settled else L = L'Old);

   --  Lease expiry: a Held lease becomes Lost; Lost / Settled are unchanged.
   procedure Expire_Lease (L : in out Lease_Status)
     with Post => (if L'Old = Held then L = Lost else L = L'Old);

   --  ─── 5. RPC-scoped AIMD gate ─────────────────────────────────────────────

   type RPC_Kind is (Activate, Complete, Fail, Throw);

   function Uses_Backpressure_Gate (RPC : RPC_Kind) return Boolean
     with Post => Uses_Backpressure_Gate'Result = (RPC = Activate);

   --  May an RPC of this kind be issued now, given Outstanding gated RPCs?
   --  Settling RPCs are always admitted regardless of Current_Limit.
   function Admits_RPC
     (B           : Backpressure_State;
      RPC         : RPC_Kind;
      Outstanding : Slot_Count) return Boolean
     with Post =>
       Admits_RPC'Result =
         (if Uses_Backpressure_Gate (RPC)
          then Outstanding < B.Current_Limit
          else True);

   --  ─── 6. Handler-execution permits (independent of activation slots) ────

   type Handler_Permit_State is record
      Max_Handlers : Positive_Slots := 32;
      Busy         : Slot_Count     := 0;
   end record
     with Dynamic_Predicate =>
       Handler_Permit_State.Busy <= Handler_Permit_State.Max_Handlers;

   function Make_Handler_Permits
     (Max_Handlers : Positive_Slots) return Handler_Permit_State
     with Post => Make_Handler_Permits'Result.Max_Handlers = Max_Handlers
                  and then Make_Handler_Permits'Result.Busy = 0;

   procedure Acquire_Handler
     (H : in out Handler_Permit_State; Acquired : out Boolean)
     with Post =>
       H.Max_Handlers = H'Old.Max_Handlers
       and then Acquired = (H'Old.Busy < H'Old.Max_Handlers)
       and then (if Acquired then H.Busy = H'Old.Busy + 1
                 else H.Busy = H'Old.Busy);

   procedure Release_Handler (H : in out Handler_Permit_State)
     with Post =>
       H.Max_Handlers = H'Old.Max_Handlers
       and then (if H'Old.Busy = 0 then H.Busy = 0
                 else H.Busy = H'Old.Busy - 1);

   --  ─── 8. HTTP permit gate (JS BackpressureManager, integer knobs) ─────
   --
   --  Limits how many *initiating* RPCs may be in flight. Completing /
   --  failing / throwing a job MUST NOT go through this gate (dlang#50).
   --  Worker maxJobs is Worker_Slot_State — a different counter.
   --
   --  Matches orchestration-cluster-api-js src/runtime/backpressure.ts
   --  BALANCED defaults, with floats replaced by integer ratios:
   --    soft scale      = ceil(permits * Soft_Num / Soft_Den)   (7/10)
   --    severe scale    = ceil(permits * Severe_Num / Severe_Den) (1/2)
   --    healthy grow    = ceil(permits * Grow_Num / Grow_Den)   (3/2)
   --  Time is an argument (Now_Ms). Waiter queue, sleep, rng are adapters.
   --
   --  Guarantees:
   --    * Unlimited xor Capped (never both)
   --    * When Capped, Permits_Max >= Floor and In_Flight <= Permits_Max
   --    * Observe_Only never leaves Unlimited and never takes a permit
   --    * First backpressure from Unlimited bootstraps to Bootstrap (16)
   --    * Soft/severe scale never raises Permits_Max and never goes below Floor
   --    * Acquire on Unlimited succeeds iff In_Flight + Carried < Slot_Count'Last
   --      and does not change In_Flight (it is counted in Carried, so a
   --      later cap sees it). At saturation it is refused, never uncounted.
   --    * Acquire on Capped succeeds iff In_Flight + Carried < Permits_Max
   --    * In_Flight + Carried <= Slot_Count'Last always, so moving permits
   --      between the two counters never saturates and never drops one
   --    * Release consumes the token. A second release, or an uncounted
   --      token, is a no-op. A token from a previous generation never
   --      decrements the current epoch's In_Flight (it drains Carried,
   --      where that epoch's outstanding calls live). A current-epoch
   --      token drains In_Flight, then Carried (scale-down surplus).
   --    * Leaving Unlimited, and returning to it, bumps Generation so a
   --      token from the previous epoch cannot free a later epoch's permit.
   --    * Sustained healthy (Elapsed (Now, Healthy_Since) >= Unlimited_After_Ms)
   --      returns to Unlimited, moving In_Flight into Carried
   --
   --  Outstanding permits are In_Flight + Carried in every mode, so a
   --  permit taken while Unlimited, or before a scale-down clamp, is
   --  never forgotten and its Release never frees a capped slot it did
   --  not occupy.
   --
   --  Time: Gate_Ms is a wrapping clock (the adapter reduces its
   --  monotonic clock modulo Gate_Ms'Last + 1). All deltas go through
   --  Elapsed_Ms, which is modular, so a wrap never freezes recovery.

   subtype Gate_Ms is Natural range 0 .. 1_000_000_000;

   --  Gate timing knobs (recovery interval, decay quiet, unlimited-after).
   --  Distinct from Positive_Ms (the retry-delay bound, 10 min) so long
   --  configured settings are kept. Capped at 24 h, far below the
   --  Gate_Ms wrap period, so modular Elapsed_Ms comparisons stay valid.
   subtype Gate_Duration_Ms is Natural range 1 .. 86_400_000;

   --  Modular distance from Since to Now on the wrapping Gate_Ms clock.
   function Elapsed_Ms (Now, Since : Gate_Ms) return Gate_Ms is
     (if Now >= Since then Now - Since
      else Now + (Gate_Ms'Last - Since) + 1);

   --  Epoch stamped on a permit. Bumped when the gate leaves Unlimited
   --  and when it returns, so a token from the previous epoch cannot
   --  decrement the new epoch's In_Flight. An epoch is never reused
   --  while its tokens can be live: the gate only returns to Unlimited
   --  when Generation <= Last - 2, so Unlimited always has a fresh
   --  capped epoch to leave into (Unlimited => Generation < Last). Once
   --  exhausted, the gate stays Capped for good (single epoch, so every
   --  live token is of that epoch and accounting stays exact).
   subtype Gate_Generation is Natural range 0 .. 1_000_000_000;

   --  Returned by Acquire_Permit and handed back to Release_Permit.
   --  Counted is cleared by Release_Permit, so releasing the same
   --  token twice is a no-op. Generation is the gate epoch at acquire.
   --  Only a counted token from the current epoch decrements In_Flight.
   type Permit_Token is record
      Counted    : Boolean         := False;
      Generation : Gate_Generation := 0;
   end record;
   --  Ratios are exact GCD-reduced percentages (N/100), so the
   --  denominator divides 100 and the grow numerator is capped at 1000%.
   subtype Soft_Numerator is Positive range 1 .. 100;
   subtype Soft_Denominator is Positive range 1 .. 100;
   subtype Grow_Numerator is Positive range 2 .. 1_000;
   subtype Grow_Denominator is Positive range 1 .. 100;

   type Gate_Severity is (Healthy, Soft, Severe);

   type Http_Gate_State is record
      Observe_Only       : Boolean          := False;
      Unlimited          : Boolean          := True;
      Permits_Max        : Positive_Slots   := 16;
      In_Flight          : Slot_Count       := 0;
      Carried            : Slot_Count       := 0;
      Floor              : Positive_Slots   := 1;
      Bootstrap          : Positive_Slots   := 16;
      Soft_Num           : Soft_Numerator   := 7;
      Soft_Den           : Soft_Denominator := 10;
      Severe_Num         : Soft_Numerator   := 1;
      Severe_Den         : Soft_Denominator := 2;
      Grow_Num           : Grow_Numerator   := 3;
      Grow_Den           : Grow_Denominator := 2;
      --  False: an explicit JS multiplier <= 100% (ceil(P * m) never
      --  exceeds P), so the healthy phase holds Permits_Max.
      Grow_Enabled       : Boolean          := True;
      Severe_Threshold   : Recovery_Threshold := 3;
      Consecutive        : Natural          := 0;
      Severity           : Gate_Severity    := Healthy;
      Last_Event_Ms      : Gate_Ms          := 0;
      Last_Recover_Ms    : Gate_Ms          := 0;
      Healthy_Since_Ms   : Gate_Ms          := 0;
      Has_Healthy_Since  : Boolean          := False;
      Recovery_Interval  : Gate_Duration_Ms      := 1_000;
      --  0 = no additive recovery while Soft/Severe.
      Recovery_Step      : Slot_Count       := 1;
      Decay_Quiet_Ms     : Gate_Duration_Ms      := 2_000;
      Unlimited_After_Ms : Gate_Duration_Ms      := 30_000;
      --  True = explicit UNLIMITED_AFTER_HEALTHY_MS=0: return to
      --  Unlimited as soon as Healthy is reached (JS parity).
      Unlimited_Immediate   : Boolean          := False;
      --  Bumped on leaving Unlimited and on returning to it.
      Generation            : Gate_Generation  := 0;
   end record
     with Dynamic_Predicate =>
       Http_Gate_State.Soft_Num <= Http_Gate_State.Soft_Den
       and then Http_Gate_State.Severe_Num <= Http_Gate_State.Severe_Den
       and then Http_Gate_State.Grow_Num > Http_Gate_State.Grow_Den
       and then Http_Gate_State.Floor <= Http_Gate_State.Bootstrap
       and then Http_Gate_State.Floor <= Http_Gate_State.Permits_Max
       and then Natural (Http_Gate_State.In_Flight)
                  + Natural (Http_Gate_State.Carried)
                <= Natural (Slot_Count'Last)
       and then (if Http_Gate_State.Observe_Only then
                   Http_Gate_State.Unlimited)
       and then (if Http_Gate_State.Unlimited
                   and then not Http_Gate_State.Observe_Only
                 then
                   Http_Gate_State.Generation < Gate_Generation'Last)
       and then (if Http_Gate_State.Unlimited then
                   Http_Gate_State.In_Flight = 0
                 else
                   Http_Gate_State.In_Flight
                     <= Http_Gate_State.Permits_Max);

   function Make_Http_Gate
     (Observe_Only : Boolean := False) return Http_Gate_State
     with Post =>
       Make_Http_Gate'Result.Observe_Only = Observe_Only
       and then Make_Http_Gate'Result.Unlimited
       and then Make_Http_Gate'Result.In_Flight = 0
       and then Make_Http_Gate'Result.Carried = 0
       and then Make_Http_Gate'Result.Severity = Healthy
       and then Make_Http_Gate'Result.Consecutive = 0
       and then Make_Http_Gate'Result.Generation = 0;

   --  Same as Make_Http_Gate, with JS-shaped knobs applied. Percentages
   --  are already reduced to integer ratios by the adapter
   --  (70 => 7/10, 150 => 3/2). Floor must not exceed Bootstrap.
   function Make_Http_Gate
     (Observe_Only       : Boolean;
      Bootstrap          : Positive_Slots;
      Floor              : Positive_Slots;
      Soft_Num           : Soft_Numerator;
      Soft_Den           : Soft_Denominator;
      Severe_Num         : Soft_Numerator;
      Severe_Den         : Soft_Denominator;
      Grow_Num           : Grow_Numerator;
      Grow_Den           : Grow_Denominator;
      Severe_Threshold   : Recovery_Threshold;
      Recovery_Interval  : Gate_Duration_Ms;
      Recovery_Step      : Slot_Count;
      Decay_Quiet_Ms     : Gate_Duration_Ms;
      Unlimited_After_Ms : Gate_Duration_Ms;
      Grow_Enabled       : Boolean := True;
      Unlimited_Immediate   : Boolean := False) return Http_Gate_State
     with Pre =>
       Soft_Num <= Soft_Den
       and then Severe_Num <= Severe_Den
       and then Grow_Num > Grow_Den
       and then Floor <= Bootstrap,
          Post =>
       Make_Http_Gate'Result.Observe_Only = Observe_Only
       and then Make_Http_Gate'Result.Unlimited
       and then Make_Http_Gate'Result.In_Flight = 0
       and then Make_Http_Gate'Result.Carried = 0
       and then Make_Http_Gate'Result.Severity = Healthy
       and then Make_Http_Gate'Result.Consecutive = 0
       and then Make_Http_Gate'Result.Generation = 0
       and then Make_Http_Gate'Result.Bootstrap = Bootstrap
       and then Make_Http_Gate'Result.Floor = Floor
       and then Make_Http_Gate'Result.Soft_Num = Soft_Num
       and then Make_Http_Gate'Result.Soft_Den = Soft_Den
       and then Make_Http_Gate'Result.Severe_Num = Severe_Num
       and then Make_Http_Gate'Result.Severe_Den = Severe_Den
       and then Make_Http_Gate'Result.Grow_Num = Grow_Num
       and then Make_Http_Gate'Result.Grow_Den = Grow_Den
       and then Make_Http_Gate'Result.Grow_Enabled = Grow_Enabled
       and then Make_Http_Gate'Result.Severe_Threshold = Severe_Threshold
       and then Make_Http_Gate'Result.Recovery_Interval = Recovery_Interval
       and then Make_Http_Gate'Result.Recovery_Step = Recovery_Step
       and then Make_Http_Gate'Result.Decay_Quiet_Ms = Decay_Quiet_Ms
       and then Make_Http_Gate'Result.Unlimited_After_Ms = Unlimited_After_Ms
       and then Make_Http_Gate'Result.Unlimited_Immediate = Unlimited_Immediate;

   --  The admission test Acquire_Permit uses; adapters use it as the
   --  waiter barrier so a woken waiter is guaranteed a permit.
   function Can_Acquire (G : Http_Gate_State) return Boolean is
     (if G.Observe_Only or else G.Unlimited then
        Natural (G.In_Flight) + Natural (G.Carried)
          < Natural (Slot_Count'Last)
      else
        Natural (G.In_Flight) + Natural (G.Carried)
          < Natural (G.Permits_Max));

   --  Immediate acquire. Waiter queue is an adapter concern: if this
   --  returns False the adapter may block or fail-fast.
   procedure Acquire_Permit
     (G        : in out Http_Gate_State;
      Acquired : out Boolean;
      Token    : out Permit_Token)
     with Post =>
       G.Observe_Only = G'Old.Observe_Only
       and then G.Unlimited = G'Old.Unlimited
       and then G.Permits_Max = G'Old.Permits_Max
       and then G.Floor = G'Old.Floor
       and then G.Bootstrap = G'Old.Bootstrap
       and then G.Generation = G'Old.Generation
       and then Acquired = Can_Acquire (G'Old)
       and then Token.Counted = Acquired
       and then Token.Generation = G.Generation
       and then (if G.Observe_Only or else G.Unlimited then
                   G.In_Flight = G'Old.In_Flight
                   and then (if Acquired then
                               G.Carried = G'Old.Carried + 1
                             else G.Carried = G'Old.Carried)
                 else
                   G.Carried = G'Old.Carried
                   and then (if Acquired then
                               G.In_Flight = G'Old.In_Flight + 1
                             else
                               G.In_Flight = G'Old.In_Flight));

   procedure Release_Permit
     (G     : in out Http_Gate_State;
      Token : in out Permit_Token)
     with Post =>
       G.Observe_Only = G'Old.Observe_Only
       and then G.Unlimited = G'Old.Unlimited
       and then G.Permits_Max = G'Old.Permits_Max
       and then G.Generation = G'Old.Generation
       and then not Token.Counted
       and then Token.Generation = Token'Old.Generation
       and then (if not Token'Old.Counted then
                   G.In_Flight = G'Old.In_Flight
                   and then G.Carried = G'Old.Carried
                 elsif G'Old.Unlimited
                   or else Token'Old.Generation /= G.Generation
                 then
                   G.In_Flight = G'Old.In_Flight
                   and then (if G'Old.Carried > 0 then
                               G.Carried = G'Old.Carried - 1
                             else
                               G.Carried = 0)
                 elsif G'Old.In_Flight > 0 then
                   G.In_Flight = G'Old.In_Flight - 1
                   and then G.Carried = G'Old.Carried
                 elsif G'Old.Carried > 0 then
                   G.Carried = G'Old.Carried - 1
                   and then G.In_Flight = 0
                 else
                   G.In_Flight = 0
                   and then G.Carried = 0);

   --  A 429 / RESOURCE_EXHAUSTED. Now_Ms is the adapter clock.
   procedure On_Http_Backpressure
     (G      : in out Http_Gate_State;
      Now_Ms : Gate_Ms)
     with Post =>
       G.Observe_Only = G'Old.Observe_Only
       and then G.Floor = G'Old.Floor
       and then G.Bootstrap = G'Old.Bootstrap
       and then G.Last_Event_Ms = Now_Ms
       and then not G.Has_Healthy_Since
       and then (if G.Observe_Only or else not G'Old.Unlimited
                   or else G'Old.Generation = Gate_Generation'Last
                 then G.Generation = G'Old.Generation
                 else G.Generation = G'Old.Generation + 1)
       and then (if G.Observe_Only then
                   G.Unlimited
                   and then G.In_Flight = 0
                 else
                   not G.Unlimited
                   and then G.Permits_Max >= G.Floor
                   and then G.In_Flight <= G.Permits_Max
                   and then G.Permits_Max <=
                     (if G'Old.Unlimited then G.Bootstrap
                      else G'Old.Permits_Max));

   --  A successful initiating RPC. Piggy-backs time-based recovery.
   procedure On_Http_Healthy
     (G      : in out Http_Gate_State;
      Now_Ms : Gate_Ms)
     with Post =>
       G.Observe_Only = G'Old.Observe_Only
       and then G.Floor = G'Old.Floor
       and then G.Bootstrap = G'Old.Bootstrap
       and then Natural (G.Generation) >= Natural (G'Old.Generation)
       and then Natural (G.Generation) <= Natural (G'Old.Generation) + 1
       and then (if G.Unlimited then G.In_Flight = 0
                 else G.In_Flight <= G.Permits_Max
                      and then G.Permits_Max >= G.Floor);

   function Gate_Is_Unlimited (G : Http_Gate_State) return Boolean
     with Post => Gate_Is_Unlimited'Result = G.Unlimited;

   function Gate_Permits_Max (G : Http_Gate_State) return Slot_Count
     with Post =>
       (if G.Unlimited then Gate_Permits_Max'Result = 0
        else Gate_Permits_Max'Result = G.Permits_Max);

   --  Read-only sample for a 1 Hz clientBp timeline (sdk-performance-matrix).
   --  Permits_Max is 0 when Unlimited (same convention as Gate_Permits_Max).
   --  In_Flight is the OUTSTANDING call count, In_Flight + Carried, so busy
   --  Unlimited/LEGACY gates and capped drains report every live call.
   --  Waiting is adapter-only and is not in this record.
   type Gate_Snapshot is record
      Severity    : Gate_Severity;
      Permits_Max : Slot_Count;
      In_Flight   : Slot_Count;
      Consecutive : Natural;
   end record;

   function Snapshot (G : Http_Gate_State) return Gate_Snapshot
     with Post =>
       Snapshot'Result.Severity = G.Severity
       and then Natural (Snapshot'Result.In_Flight)
                  = Natural (G.In_Flight) + Natural (G.Carried)
       and then Snapshot'Result.Consecutive = G.Consecutive
       and then Snapshot'Result.Permits_Max = Gate_Permits_Max (G);

   --  ─── 9. Handler settlement ────────────────────────────────────────────────
   --
   --  What the harness sends after the user handler returns or raises.
   --  Pure: no tasks, no HTTP, no exception inspection, no JSON.
   --
   --  The adapter classifies the outcome before calling:
   --    Returned       the handler returned Kind;
   --    Raised         the handler raised, and the exception was not a job
   --                   command error for this same job;
   --    Command_Error  the handler raised a job-command error for this job.
   --  Ledger_Terminal is the per-activation ledger flag (a terminal command
   --  was recorded, or its outcome is unknown).
   --
   --  Job_Retries is the activation's retries. Asked_Retries is Fail's
   --  Retries; a negative value means max(0, Job_Retries - 1).
   --
   --  A raise is a fail, never a BPMN error. A recorded terminal command
   --  suppresses the command that would have been sent, except a returned
   --  Leave, which already sends nothing and is not a skip. A job-command
   --  error for this job sends nothing. Throw does not carry a retry count.

   type Handler_Outcome is (Returned, Raised, Command_Error);

   type Settlement_Kind is (Complete, Leave, Fail, Throw);

   type Handler_Command is (None, Complete, Fail, Throw);

   type Handler_Reason is (Apply, Leave, Skip_Ledger, Command_Error);

   type Handler_Decision is record
      Command    : Handler_Command := None;
      Retries    : Natural := 0;
      Reason     : Handler_Reason := Apply;
      Suppressed : Handler_Command := None;
   end record;

   function Decide_Handler
     (Outcome         : Handler_Outcome;
      Kind            : Settlement_Kind := Complete;
      Ledger_Terminal : Boolean := False;
      Job_Retries     : Natural := 1;
      Asked_Retries   : Integer := -1) return Handler_Decision
   with Post =>
     (if Ledger_Terminal then Decide_Handler'Result.Command = None)
     and then (if Decide_Handler'Result.Command /= Fail then
                 Decide_Handler'Result.Retries = 0)
     and then (if Outcome = Raised then
                 Decide_Handler'Result.Command /= Throw)
     and then (if Outcome = Raised and then not Ledger_Terminal then
                 Decide_Handler'Result.Command = Fail
                 and then Decide_Handler'Result.Reason = Apply
                 and then Decide_Handler'Result.Retries =
                   (if Job_Retries > 0 then Job_Retries - 1 else 0))
     and then (if Outcome = Command_Error and then not Ledger_Terminal then
                 Decide_Handler'Result.Command = None
                 and then Decide_Handler'Result.Reason = Command_Error)
     and then (if Outcome = Returned and then not Ledger_Terminal
                 and then Kind = Complete
               then Decide_Handler'Result.Command = Complete
                    and then Decide_Handler'Result.Reason = Apply)
     and then (if Outcome = Returned and then not Ledger_Terminal
                 and then Kind = Leave
               then Decide_Handler'Result.Command = None
                    and then Decide_Handler'Result.Reason = Leave)
     and then (if Outcome = Returned and then not Ledger_Terminal
                 and then Kind = Throw
               then Decide_Handler'Result.Command = Throw
                    and then Decide_Handler'Result.Reason = Apply)
     and then (if Outcome = Returned and then not Ledger_Terminal
                 and then Kind = Fail
               then Decide_Handler'Result.Command = Fail
                    and then Decide_Handler'Result.Reason = Apply
                    and then Decide_Handler'Result.Retries =
                      (if Asked_Retries >= 0 then Natural (Asked_Retries)
                       elsif Job_Retries > 0 then Job_Retries - 1
                       else 0))
     and then (if Ledger_Terminal
                 and then not (Outcome = Returned and then Kind = Leave)
               then Decide_Handler'Result.Reason = Skip_Ledger
                    and then Decide_Handler'Result.Suppressed /= None)
     and then (if Decide_Handler'Result.Reason /= Skip_Ledger then
                 Decide_Handler'Result.Suppressed = None);

   --  ─── 10. Command settlement (REST + Falcon) ─────────────────────────────
   --
   --  The lifecycle of one job command (complete / fail / throw) from send
   --  to confirmed outcome, identical for REST and Falcon
   --  (camunda/orchestration-cluster-api-ada#62). The adapter maps a REST
   --  response or a Falcon commandResult frame onto Settle_Event; the
   --  kernel says when the activation slot is freed and when the job
   --  counts as completed. Sockets, clocks and JSON stay in the adapter.
   --
   --    Pending --Send--> Sent --Ack_Ok--------------> Confirmed
   --                            --Ack_Rejected--------> Rejected
   --                            --Error_After_Send----> Unknown
   --                            --Fallback_To_Rest----> Unknown (link lost
   --                                                     after the write)
   --                            --Tick >= Ack_Timeout-> Unknown
   --                            --Ack_Not_Applied-----> Pending (429 / 503:
   --                                                     the server says the
   --                                                     command was not applied)
   --    Pending --Error_Before_Send--> Pending (Attempted; may retry)
   --    Pending --Fallback_To_Rest---> Pending on REST
   --    Pending --Abandon------------> Rejected (never applied; give up)
   --
   --  Guarantees (proved):
   --    1. Release_Slot is True exactly on entering a final state
   --       (Confirmed / Rejected / Unknown); final states are absorbing,
   --       so the slot is released exactly once. Settle_And_Release
   --       composes this with Release_Slots: no underflow, no leak.
   --    2. Count_Completed only on entering Confirmed. A handler return
   --       is not an event and never counts.
   --    3. After Error_After_Send the phase is Unknown and stays Unknown:
   --       May_Send / May_Retry are False (no resend, no failJob).
   --    4. A command is (re)sent and switches transport only while
   --       Pending. Send in any other phase is refused (Ignored).
   --    5. Bounded wait: a Tick with Elapsed_Ms >= Ack_Timeout_Ms moves
   --       Sent to Unknown. A late Ack_Ok after Unknown changes nothing.
   --    6. Duplicate_Ack and Ack_For_Unknown_Command are no-ops.

   type Settle_Phase is (Pending, Sent, Confirmed, Rejected, Unknown);

   subtype Final_Settle_Phase is Settle_Phase range Confirmed .. Unknown;

   type Settle_Transport is (Rest, Falcon);

   type Settle_Event is
     (Send,
      Ack_Ok,
      Ack_Rejected,
      Ack_Not_Applied,
      Error_Before_Send,
      Error_After_Send,
      Duplicate_Ack,
      Ack_For_Unknown_Command,
      Fallback_To_Rest,
      Abandon,
      Tick);

   type Command_Settle is record
      Phase          : Settle_Phase     := Pending;
      Transport      : Settle_Transport := Rest;
      Attempted      : Boolean          := False;
      Released       : Boolean          := False;
      Completed      : Boolean          := False;
      Ack_Timeout_Ms : Positive_Ms      := 30_000;
   end record
     with Dynamic_Predicate =>
       Command_Settle.Released = (Command_Settle.Phase in Final_Settle_Phase)
       and then Command_Settle.Completed = (Command_Settle.Phase = Confirmed);

   type Settle_Output is record
      Release_Slot    : Boolean := False;
      Count_Completed : Boolean := False;
      Ignored         : Boolean := False;
   end record;

   function Make_Command_Settle
     (Transport      : Settle_Transport;
      Ack_Timeout_Ms : Positive_Ms := 30_000) return Command_Settle
     with Post =>
       Make_Command_Settle'Result.Phase = Pending
       and then Make_Command_Settle'Result.Transport = Transport
       and then not Make_Command_Settle'Result.Attempted
       and then Make_Command_Settle'Result.Ack_Timeout_Ms = Ack_Timeout_Ms;

   function Is_Final (C : Command_Settle) return Boolean is
     (C.Phase in Final_Settle_Phase);

   --  Observations for the adapter and the harness.
   function Counts_As_Completed (C : Command_Settle) return Boolean
     with Post => Counts_As_Completed'Result = (C.Phase = Confirmed);

   function May_Release_Slot (C : Command_Settle) return Boolean
     with Post => May_Release_Slot'Result = (C.Phase in Final_Settle_Phase);

   function May_Send (C : Command_Settle) return Boolean
     with Post => May_Send'Result = (C.Phase = Pending);

   function May_Retry (C : Command_Settle) return Boolean
     with Post => May_Retry'Result = (C.Phase = Pending and then C.Attempted);

   --  One event. Elapsed_Ms is read by Tick only: the time since Send.
   procedure Settle_Step
     (C          : in out Command_Settle;
      Event      : Settle_Event;
      Output     : out Settle_Output;
      Elapsed_Ms : Natural := 0)
     with Post =>
       C.Ack_Timeout_Ms = C'Old.Ack_Timeout_Ms
       --  1. exactly once, only on entering a final state
       and then Output.Release_Slot =
         (C'Old.Phase not in Final_Settle_Phase
          and then C.Phase in Final_Settle_Phase)
       --  final states are absorbing
       and then (if C'Old.Phase in Final_Settle_Phase then
                   C = C'Old and then Output.Ignored)
       --  2. completion counted only on Confirmed
       and then Output.Count_Completed =
         (C'Old.Phase /= Confirmed and then C.Phase = Confirmed)
       and then (if Output.Count_Completed then Event = Ack_Ok)
       and then (if C.Phase = Confirmed and then C'Old.Phase /= Confirmed
                 then C'Old.Phase = Sent)
       --  3. no resend after an unknown outcome
       and then (if Event = Error_After_Send and then C'Old.Phase = Sent
                 then C.Phase = Unknown)
       --  4. send / retry / transport switch only before send
       and then (if C.Phase = Sent and then C'Old.Phase /= Sent then
                   Event = Send and then C'Old.Phase = Pending)
       and then (if C.Transport /= C'Old.Transport then
                   C'Old.Phase = Pending and then C.Phase = Pending
                   and then Event = Fallback_To_Rest
                   and then C.Transport = Rest)
       and then (if Event = Send and then C'Old.Phase /= Pending then
                   C = C'Old and then Output.Ignored)
       --  5. bounded wait
       and then (if Event = Tick and then C'Old.Phase = Sent
                   and then Elapsed_Ms >= C'Old.Ack_Timeout_Ms
                 then C.Phase = Unknown)
       --  6. duplicate / unknown-command acks are no-ops
       and then (if Event in Duplicate_Ack | Ack_For_Unknown_Command then
                   C = C'Old and then Output.Ignored
                   and then not Output.Release_Slot
                   and then not Output.Count_Completed)
       and then (if Output.Ignored then C = C'Old);

   --  Settle_Step composed with the worker's slot accounting: the slot is
   --  released iff Output.Release_Slot, by exactly one, without underflow
   --  (the command holds a slot until it settles).
   procedure Settle_And_Release
     (C          : in out Command_Settle;
      Slots      : in out Worker_Slot_State;
      Event      : Settle_Event;
      Output     : out Settle_Output;
      Elapsed_Ms : Natural := 0)
     with Pre  => (if C.Phase not in Final_Settle_Phase then Slots.In_Flight > 0),
          Post =>
       Output.Release_Slot =
         (C'Old.Phase not in Final_Settle_Phase
          and then C.Phase in Final_Settle_Phase)
       and then Output.Count_Completed =
         (C'Old.Phase /= Confirmed and then C.Phase = Confirmed)
       and then Slots.Capacity = Slots'Old.Capacity
       and then Slots.Stopped = Slots'Old.Stopped
       and then Slots.In_Flight =
         (if Output.Release_Slot then Slots'Old.In_Flight - 1
          else Slots'Old.In_Flight);

end Camunda_Contract;
