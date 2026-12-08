package body Camunda_Contract with
  SPARK_Mode => On
is

   function Make_Slot_State (Capacity : Positive_Slots) return Worker_Slot_State is
   begin
      return (Capacity => Capacity, In_Flight => 0, Stopped => False);
   end Make_Slot_State;

   function Free_Slots (S : Worker_Slot_State) return Slot_Count is
   begin
      return S.Capacity - S.In_Flight;
   end Free_Slots;

   function Requested_Batch_Size
     (S         : Worker_Slot_State;
      Permitted : Positive_Slots) return Slot_Count
   is
      Free : constant Slot_Count := S.Capacity - S.In_Flight;
   begin
      if S.Stopped then
         return 0;
      elsif Free <= Permitted then
         return Free;
      else
         return Permitted;
      end if;
   end Requested_Batch_Size;

   procedure Reserve_Slots
     (S     : in out Worker_Slot_State;
      Count : Slot_Count;
      Taken : out Slot_Count)
   is
      Free : constant Slot_Count := S.Capacity - S.In_Flight;
   begin
      if S.Stopped then
         Taken := 0;
      elsif Count <= Free then
         Taken := Count;
         S.In_Flight := S.In_Flight + Taken;
      else
         Taken := Free;
         S.In_Flight := S.Capacity;
      end if;
   end Reserve_Slots;

   procedure Release_Slots
     (S     : in out Worker_Slot_State;
      Count : Slot_Count)
   is
   begin
      if Count >= S.In_Flight then
         S.In_Flight := 0;
      else
         S.In_Flight := S.In_Flight - Count;
      end if;
   end Release_Slots;

   procedure Release_Slots
     (S           : in out Worker_Slot_State;
      Count       : Slot_Count;
      Wake_Poller : out Boolean)
   is
      Was_Full : constant Boolean := S.In_Flight = S.Capacity;
   begin
      Release_Slots (S, Count);
      Wake_Poller := (not S.Stopped) and then Was_Full
                     and then S.In_Flight < S.Capacity;
   end Release_Slots;

   procedure Mark_Stopped (S : in out Worker_Slot_State) is
   begin
      S.Stopped := True;
   end Mark_Stopped;

   function Is_Drained (S : Worker_Slot_State) return Boolean is
   begin
      return S.Stopped and then S.In_Flight = 0;
   end Is_Drained;

   function Activation_Floor (Capacity : Positive_Slots) return Positive_Slots is
   begin
      if Capacity / 4 < 1 then
         return 1;
      else
         return Capacity / 4;
      end if;
   end Activation_Floor;

   function Make_Backpressure
     (Min_Limit       : Positive_Slots := 8;
      Max_Limit       : Positive_Slots := 32;
      Recovery_Window : Recovery_Threshold := 16;
      Observe_Only    : Boolean := False) return Backpressure_State
   is
   begin
      return
        (Min_Limit       => Min_Limit,
         Max_Limit       => Max_Limit,
         Current_Limit   => Max_Limit,
         Healthy_Streak  => 0,
         Recovery_Window => Recovery_Window,
         Observe_Only    => Observe_Only);
   end Make_Backpressure;

   procedure On_Backpressure (B : in out Backpressure_State) is
      --  Round to nearest, but always shed at least one slot (#32 review).
      Reduced : constant Natural :=
        Natural'Min (B.Current_Limit - 1, (B.Current_Limit * 9 + 5) / 10);
   begin
      if B.Observe_Only then
         return;
      elsif Reduced < B.Min_Limit then
         B.Current_Limit := B.Min_Limit;
      else
         B.Current_Limit := Reduced;
      end if;
   end On_Backpressure;

   procedure On_Healthy (B : in out Backpressure_State) is
      --  Recover by a quarter of Max_Limit (rounded up), not of the current
      --  limit, so integer rounding cannot trap a reduced limit (#32 review).
      Step : constant Positive := (B.Max_Limit + 3) / 4;
   begin
      if B.Healthy_Streak + 1 >= B.Recovery_Window then
         B.Healthy_Streak := 0;
         if B.Current_Limit + Step >= B.Max_Limit then
            B.Current_Limit := B.Max_Limit;
         else
            B.Current_Limit := B.Current_Limit + Step;
         end if;
      else
         B.Healthy_Streak := B.Healthy_Streak + 1;
      end if;
   end On_Healthy;

   function Is_Retryable_Status (Status : Integer) return Boolean is
   begin
      return Status = 0 or else Status = 429 or else Status = 502
        or else Status = 503 or else Status = 504;
   end Is_Retryable_Status;

   function Is_Backpressure_Status (Status : Integer) return Boolean is
   begin
      return Status = 429 or else Status = 503;
   end Is_Backpressure_Status;

   function Is_Job_Command_Retryable
     (Status : Integer; Request_Sent : Boolean) return Boolean is
   begin
      return Status = 429 or else Status = 503
        or else (Status = 0 and then not Request_Sent);
   end Is_Job_Command_Retryable;

   function Is_Job_Command_Outcome_Unknown
     (Status : Integer; Request_Sent : Boolean) return Boolean is
   begin
      return (Status = 0 and then Request_Sent)
        or else (Status >= 500 and then Status /= 503);
   end Is_Job_Command_Outcome_Unknown;

   function Is_Pre_Send_Curl_Error (Curl_Rc : Integer) return Boolean is
   begin
      return Curl_Rc = -1 or else Curl_Rc = 1 or else Curl_Rc = 2 or else Curl_Rc = 3 or else Curl_Rc = 5
        or else Curl_Rc = 6 or else Curl_Rc = 7 or else Curl_Rc = 35
        or else Curl_Rc = 60;
   end Is_Pre_Send_Curl_Error;

   function Retry_Delay_Ms
     (Attempt      : Attempt_Count;
      Base_Ms      : Positive_Ms;
      Max_Delay_Ms : Positive_Ms) return Positive_Ms
   is
      Delay_Ms : Positive_Ms := Base_Ms;
   begin
      for I in 2 .. Attempt loop
         pragma Loop_Invariant (Delay_Ms >= Base_Ms);
         pragma Loop_Invariant (Delay_Ms <= Max_Delay_Ms);
         if Delay_Ms > Max_Delay_Ms / 2 then
            return Max_Delay_Ms;
         end if;
         Delay_Ms := Delay_Ms * 2;
      end loop;
      return Delay_Ms;
   end Retry_Delay_Ms;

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
   is
      function Retry_Now return Retry_Decision
      is (Action       => Retry,
          Reason       => None,
          Delay_Ms     => Retry_Delay_Ms (Attempt, Base_Ms, Max_Delay_Ms),
          Next_Attempt => Attempt + 1)
      with Pre => Attempt < Attempt_Count'Last and then Base_Ms <= Max_Delay_Ms;

      function Stop (Why : Give_Up_Reason) return Retry_Decision
      is (Action => Give_Up, Reason => Why, Delay_Ms => 0, Next_Attempt => Attempt)
      with Pre => Why /= None;

      function Success return Retry_Decision
      is (Action => Done, Reason => None, Delay_Ms => 0, Next_Attempt => Attempt);

      Unknown_Now : constant Boolean :=
        Saw_Unknown
        or else Is_Job_Command_Outcome_Unknown (Status, Request_Sent);
      May_Send_Retry : constant Boolean :=
        Command = Retry_Command'(Complete)
        or else Fenced
        or else not Unknown_Now
        or else Within_Cutoff;
   begin
      if Status in 200 .. 299 then
         return Success;
      end if;

      if Class = Job then
         if Attempt > 1
           and then (Status = 404
                     or else (Status = 409 and then Fenced))
         then
            return Success;
         end if;

         if (Is_Job_Command_Retryable (Status, Request_Sent)
             or else Is_Job_Command_Outcome_Unknown (Status, Request_Sent))
           and then May_Send_Retry
         then
            if Attempt < Max_Attempts and then Attempt < Attempt_Count'Last then
               return Retry_Now;
            elsif Unknown_Now then
               return Stop (Outcome_Unknown);
            else
               return Stop (Exhausted);
            end if;
         elsif Status = 404 then
            return Stop (Not_Found);
         elsif Is_Job_Command_Outcome_Unknown (Status, Request_Sent)
           or else (Saw_Unknown
                    and then Is_Job_Command_Retryable (Status, Request_Sent))
         then
            return Stop (Outcome_Unknown);
         else
            return Stop (Terminal);
         end if;
      end if;

      if Is_Retryable_Status (Status) then
         if Attempt < Max_Attempts and then Attempt < Attempt_Count'Last then
            return Retry_Now;
         else
            return Stop (Exhausted);
         end if;
      end if;
      return Stop (Terminal);
   end Step;

   function May_Settle (L : Lease_Status) return Boolean is (L = Held);

   procedure Settle
     (L         : in out Lease_Status;
      Kind      : Settle_Kind;
      Permitted : out Boolean)
   is
      pragma Unreferenced (Kind);
   begin
      Permitted := L = Held;
      if Permitted then
         L := Settled;
      end if;
   end Settle;

   procedure Expire_Lease (L : in out Lease_Status) is
   begin
      if L = Held then
         L := Lost;
      end if;
   end Expire_Lease;

   function Uses_Backpressure_Gate (RPC : RPC_Kind) return Boolean is
     (RPC = Activate);

   function Admits_RPC
     (B           : Backpressure_State;
      RPC         : RPC_Kind;
      Outstanding : Slot_Count) return Boolean is
     (if RPC = Activate then Outstanding < B.Current_Limit else True);

   function Make_Handler_Permits
     (Max_Handlers : Positive_Slots) return Handler_Permit_State is
     ((Max_Handlers => Max_Handlers, Busy => 0));

   procedure Acquire_Handler
     (H : in out Handler_Permit_State; Acquired : out Boolean) is
   begin
      Acquired := H.Busy < H.Max_Handlers;
      if Acquired then
         H.Busy := H.Busy + 1;
      end if;
   end Acquire_Handler;

   procedure Release_Handler (H : in out Handler_Permit_State) is
   begin
      if H.Busy > 0 then
         H.Busy := H.Busy - 1;
      end if;
   end Release_Handler;

   function Scale_Down
     (Permits : Positive_Slots;
      Num     : Soft_Numerator;
      Den     : Soft_Denominator) return Positive_Slots
     with Pre  => Num <= Den,
          Post => Scale_Down'Result <= Permits
                  and then Scale_Down'Result >= 1;

   function Scale_Down
     (Permits : Positive_Slots;
      Num     : Soft_Numerator;
      Den     : Soft_Denominator) return Positive_Slots
   is
      --  ceil(P * Num / Den); P<=10000, Num<=100 so the product fits in Natural.
      Raw : constant Natural :=
        (Natural (Permits) * Natural (Num) + Natural (Den) - 1)
        / Natural (Den);
   begin
      if Raw < 1 then
         return 1;
      elsif Raw > Natural (Permits) then
         return Permits;
      else
         return Positive_Slots (Raw);
      end if;
   end Scale_Down;

   --  Intentional, behaviourally irrelevant deviation from JS: recovery
   --  saturates at Positive_Slots'Last (10,000) where JS stores the
   --  unbounded multiplicative result.  The two only differ when more than
   --  10,000 requests are in flight in the ~14 s before the gate goes
   --  unlimited, which does not happen in practice.
   function Scale_Up
     (Permits : Positive_Slots;
      Num     : Grow_Numerator;
      Den     : Grow_Denominator) return Positive_Slots
     with Pre  => Num > Den,
          Post => Scale_Up'Result >= Permits;

   function Scale_Up
     (Permits : Positive_Slots;
      Num     : Grow_Numerator;
      Den     : Grow_Denominator) return Positive_Slots
   is
      Raw : constant Natural :=
        (Natural (Permits) * Natural (Num) + Natural (Den) - 1)
        / Natural (Den);
   begin
      if Raw > Natural (Positive_Slots'Last) then
         return Positive_Slots'Last;
      elsif Raw < Natural (Permits) then
         return Permits;
      else
         return Positive_Slots (Raw);
      end if;
   end Scale_Up;

   function Clamp_In_Flight
     (In_Flight : Slot_Count; Cap : Positive_Slots) return Slot_Count
   is
     (if In_Flight > Cap then Cap else In_Flight);

   function Make_Http_Gate
     (Observe_Only : Boolean := False) return Http_Gate_State is
   begin
      return Make_Http_Gate
        (Observe_Only       => Observe_Only,
         Bootstrap          => 16,
         Floor              => 1,
         Soft_Num           => 7,
         Soft_Den           => 10,
         Severe_Num         => 1,
         Severe_Den         => 2,
         Grow_Num           => 3,
         Grow_Den           => 2,
         Grow_Enabled       => True,
         Severe_Threshold   => 3,
         Recovery_Interval  => 1_000,
         Recovery_Step      => 1,
         Decay_Quiet_Ms     => 2_000,
         Unlimited_After_Ms => 30_000,
         Unlimited_Immediate   => False);
   end Make_Http_Gate;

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
      Unlimited_Immediate   : Boolean := False) return Http_Gate_State is
   begin
      return
        (Observe_Only       => Observe_Only,
         Unlimited          => True,
         Permits_Max        => Bootstrap,
         In_Flight          => 0,
         Carried            => 0,
         Floor              => Floor,
         Bootstrap          => Bootstrap,
         Soft_Num           => Soft_Num,
         Soft_Den           => Soft_Den,
         Severe_Num         => Severe_Num,
         Severe_Den         => Severe_Den,
         Grow_Num           => Grow_Num,
         Grow_Den           => Grow_Den,
         Grow_Enabled       => Grow_Enabled,
         Severe_Threshold   => Severe_Threshold,
         Consecutive        => 0,
         Severity           => Healthy,
         Last_Event_Ms      => 0,
         Last_Recover_Ms    => 0,
         Healthy_Since_Ms   => 0,
         Has_Healthy_Since  => False,
         Recovery_Interval  => Recovery_Interval,
         Recovery_Step      => Recovery_Step,
         Decay_Quiet_Ms     => Decay_Quiet_Ms,
         Unlimited_After_Ms => Unlimited_After_Ms,
         Unlimited_Immediate   => Unlimited_Immediate,
         Generation            => 0);
   end Make_Http_Gate;

   procedure Acquire_Permit
     (G        : in out Http_Gate_State;
      Acquired : out Boolean;
      Token    : out Permit_Token) is
   begin
      if G.Observe_Only or else G.Unlimited then
         --  In_Flight = 0 here; refuse at saturation rather than hand
         --  out a permit the counters cannot see.
         if Natural (G.In_Flight) + Natural (G.Carried)
              < Natural (Slot_Count'Last)
         then
            G.Carried := G.Carried + 1;
            Acquired := True;
            Token.Counted := True;
         else
            Acquired := False;
            Token.Counted := False;
         end if;
      elsif Natural (G.In_Flight) + Natural (G.Carried)
              < Natural (G.Permits_Max)
      then
         G.In_Flight := G.In_Flight + 1;
         Acquired := True;
         Token.Counted := True;
      else
         Acquired := False;
         Token.Counted := False;
      end if;
      Token.Generation := G.Generation;
   end Acquire_Permit;

   procedure Release_Permit
     (G     : in out Http_Gate_State;
      Token : in out Permit_Token)
   is
      Live : constant Boolean := Token.Counted;
      Gen  : constant Gate_Generation := Token.Generation;
   begin
      --  Consume first, so a second release of this token is a no-op
      --  even if the counters still have room.
      Token.Counted := False;
      if not Live then
         null;
      elsif G.Unlimited or else Gen /= G.Generation then
         --  Previous-epoch occupancy, and every unlimited-epoch call,
         --  lives in Carried. Never touch the current epoch's In_Flight.
         if G.Carried > 0 then
            G.Carried := G.Carried - 1;
         end if;
      elsif G.In_Flight > 0 then
         G.In_Flight := G.In_Flight - 1;
      elsif G.Carried > 0 then
         --  Scale-down surplus of the current epoch.
         G.Carried := G.Carried - 1;
      end if;
   end Release_Permit;

   procedure On_Http_Backpressure
     (G      : in out Http_Gate_State;
      Now_Ms : Gate_Ms)
   is
      Next : Positive_Slots;
   begin
      G.Last_Event_Ms := Now_Ms;
      G.Has_Healthy_Since := False;
      G.Healthy_Since_Ms := 0;
      if G.Consecutive < Natural'Last then
         G.Consecutive := G.Consecutive + 1;
      end if;

      if G.Observe_Only then
         if G.Consecutive >= Natural (G.Severe_Threshold) then
            G.Severity := Severe;
         elsif G.Severity = Healthy then
            G.Severity := Soft;
         end if;
         return;
      end if;

      if G.Unlimited then
         --  Bootstrap first so Permits_Max >= Floor holds when we leave
         --  Unlimited (Floor <= Bootstrap is a type invariant).
         --  In_Flight is 0 here; permits taken while Unlimited stay in
         --  Carried and keep counting against the new cap.
         G.Permits_Max := G.Bootstrap;
         G.Unlimited := False;
         --  New epoch. Tokens taken while Unlimited keep their old
         --  generation and can only drain Carried, never this epoch's
         --  In_Flight. Unlimited => Generation < Last, so this
         --  epoch is always fresh.
         G.Generation := G.Generation + 1;
      end if;

      if G.Consecutive >= Natural (G.Severe_Threshold) then
         G.Severity := Severe;
         Next := Scale_Down (G.Permits_Max, G.Severe_Num, G.Severe_Den);
      elsif G.Severity = Healthy then
         G.Severity := Soft;
         Next := Scale_Down (G.Permits_Max, G.Soft_Num, G.Soft_Den);
      else
         Next := Scale_Down (G.Permits_Max, G.Soft_Num, G.Soft_Den);
      end if;

      if Next < G.Floor then
         Next := G.Floor;
      end if;
      if Next < G.Permits_Max then
         --  Clamp first so In_Flight <= Permits_Max holds after the write;
         --  the clamped-off surplus moves to Carried so it is not lost.
         --  Shrink In_Flight before growing Carried so the total never
         --  exceeds Slot_Count'Last between the two writes.
         declare
            Kept    : constant Slot_Count := Clamp_In_Flight (G.In_Flight, Next);
            Surplus : constant Slot_Count := G.In_Flight - Kept;
         begin
            G.In_Flight := Kept;
            G.Carried := G.Carried + Surplus;
         end;
         G.Permits_Max := Next;
      end if;
   end On_Http_Backpressure;

   procedure Maybe_Recover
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

   procedure Maybe_Recover
     (G      : in out Http_Gate_State;
      Now_Ms : Gate_Ms)
   is
      Grown : Positive_Slots;
      Quiet : Boolean;
   begin
      if G.Observe_Only or else G.Unlimited then
         return;
      end if;
      if Elapsed_Ms (Now_Ms, G.Last_Recover_Ms)
           < Gate_Ms (G.Recovery_Interval)
      then
         return;
      end if;
      G.Last_Recover_Ms := Now_Ms;

      Quiet := Elapsed_Ms (Now_Ms, G.Last_Event_Ms)
                 > Gate_Ms (G.Decay_Quiet_Ms);
      if Quiet then
         if G.Severity = Severe then
            G.Severity := Soft;
         elsif G.Severity = Soft then
            G.Severity := Healthy;
            G.Has_Healthy_Since := True;
            G.Healthy_Since_Ms := Now_Ms;
            G.Consecutive := 0;
         end if;
      end if;

      if G.Severity /= Healthy then
         if G.Permits_Max < G.Bootstrap then
            if G.Permits_Max <= Positive_Slots'Last - G.Recovery_Step then
               Grown := G.Permits_Max + G.Recovery_Step;
            else
               Grown := Positive_Slots'Last;
            end if;
            if Grown > G.Bootstrap then
               Grown := G.Bootstrap;
            end if;
            G.Permits_Max := Grown;
         end if;
      else
         --  Returning needs two fresh epochs (this one, and the capped
         --  one we later leave into); when exhausted, stay Capped.
         if G.Has_Healthy_Since
           and then G.Generation <= Gate_Generation'Last - 2
           and then (G.Unlimited_Immediate
                     or else Elapsed_Ms (Now_Ms, G.Healthy_Since_Ms)
                               >= Gate_Ms (G.Unlimited_After_Ms))
         then
            --  In_Flight first so the Unlimited => In_Flight = 0
            --  predicate cannot fire between the two assignments.
            --  Outstanding capped permits move to Carried, not to 0.
            declare
               Moved : constant Slot_Count := G.In_Flight;
            begin
               G.In_Flight := 0;
               G.Carried := G.Carried + Moved;
            end;
            G.Generation := G.Generation + 1;
            G.Unlimited := True;
            return;
         end if;
         if G.Grow_Enabled then
            Grown := Scale_Up (G.Permits_Max, G.Grow_Num, G.Grow_Den);
            G.Permits_Max := Grown;
         end if;
      end if;
   end Maybe_Recover;

   procedure On_Http_Healthy
     (G      : in out Http_Gate_State;
      Now_Ms : Gate_Ms) is
   begin
      Maybe_Recover (G, Now_Ms);
   end On_Http_Healthy;

   function Gate_Is_Unlimited (G : Http_Gate_State) return Boolean is
     (G.Unlimited);

   function Gate_Permits_Max (G : Http_Gate_State) return Slot_Count is
     (if G.Unlimited then 0 else G.Permits_Max);

   function Snapshot (G : Http_Gate_State) return Gate_Snapshot is
     (Severity    => G.Severity,
      Permits_Max => Gate_Permits_Max (G),
      In_Flight   => G.In_Flight + G.Carried,
      Consecutive => G.Consecutive);

   function Fail_Retries (Asked : Integer; Job_Retries : Natural) return Natural is
     (if Asked >= 0 then Natural (Asked)
      elsif Job_Retries > 0 then Job_Retries - 1
      else 0);

   function Decide_Handler
     (Outcome         : Handler_Outcome;
      Kind            : Settlement_Kind := Complete;
      Ledger_Terminal : Boolean := False;
      Job_Retries     : Natural := 1;
      Asked_Retries   : Integer := -1) return Handler_Decision
   is
      Skip : constant Boolean :=
        Ledger_Terminal
        and then not (Outcome = Returned and then Kind = Leave);
   begin
      if Skip then
         return
           (Command    => None,
            Retries    => 0,
            Reason     => Skip_Ledger,
            Suppressed =>
              (if Outcome /= Returned then Fail
               else (case Kind is
                       when Complete => Complete,
                       when Leave    => Fail,
                       when Fail     => Fail,
                       when Throw    => Throw)));
      elsif Outcome = Command_Error then
         return (Command => None, Retries => 0,
                 Reason => Command_Error, Suppressed => None);
      elsif Outcome = Raised then
         return (Command => Fail,
                 Retries => Fail_Retries (-1, Job_Retries),
                 Reason => Apply, Suppressed => None);
      else
         case Kind is
            when Complete =>
               return (Command => Complete, Retries => 0,
                       Reason => Apply, Suppressed => None);
            when Leave =>
               return (Command => None, Retries => 0,
                       Reason => Leave, Suppressed => None);
            when Throw =>
               return (Command => Throw, Retries => 0,
                       Reason => Apply, Suppressed => None);
            when Fail =>
               return (Command => Fail,
                       Retries => Fail_Retries (Asked_Retries, Job_Retries),
                       Reason => Apply, Suppressed => None);
         end case;
      end if;
   end Decide_Handler;

   function Make_Command_Settle
     (Transport      : Settle_Transport;
      Ack_Timeout_Ms : Positive_Ms := 30_000) return Command_Settle is
   begin
      return (Phase          => Pending,
              Transport      => Transport,
              Attempted      => False,
              Released       => False,
              Completed      => False,
              Ack_Timeout_Ms => Ack_Timeout_Ms);
   end Make_Command_Settle;

   function Counts_As_Completed (C : Command_Settle) return Boolean is
     (C.Phase = Confirmed);

   function May_Release_Slot (C : Command_Settle) return Boolean is
     (C.Phase in Final_Settle_Phase);

   function May_Send (C : Command_Settle) return Boolean is
     (C.Phase = Pending);

   function May_Retry (C : Command_Settle) return Boolean is
     (C.Phase = Pending and then C.Attempted);

   procedure Settle_Step
     (C          : in out Command_Settle;
      Event      : Settle_Event;
      Output     : out Settle_Output;
      Elapsed_Ms : Natural := 0)
   is
      procedure Finish (P : Final_Settle_Phase) with
        Pre  => C.Phase not in Final_Settle_Phase,
        Post => C.Phase = P
                and then C.Transport = C'Old.Transport
                and then C.Attempted = C'Old.Attempted
                and then C.Ack_Timeout_Ms = C'Old.Ack_Timeout_Ms
                and then Output.Release_Slot
                and then Output.Count_Completed = (P = Confirmed)
                and then not Output.Ignored;

      procedure Finish (P : Final_Settle_Phase) is
      begin
         C := (Phase          => P,
               Transport      => C.Transport,
               Attempted      => C.Attempted,
               Released       => True,
               Completed      => P = Confirmed,
               Ack_Timeout_Ms => C.Ack_Timeout_Ms);
         Output := (Release_Slot    => True,
                    Count_Completed => P = Confirmed,
                    Ignored         => False);
      end Finish;
   begin
      Output := (Release_Slot => False, Count_Completed => False,
                 Ignored => True);
      if C.Phase in Final_Settle_Phase then
         return;
      end if;
      case Event is
         when Send =>
            if C.Phase = Pending then
               C.Phase := Sent;
               Output.Ignored := False;
            end if;
         when Ack_Ok =>
            if C.Phase = Sent then
               Finish (Confirmed);
            end if;
         when Ack_Rejected =>
            if C.Phase = Sent then
               Finish (Rejected);
            end if;
         when Ack_Not_Applied =>
            if C.Phase = Sent then
               C.Phase := Pending;
               C.Attempted := True;
               Output.Ignored := False;
            end if;
         when Error_Before_Send =>
            if C.Phase = Pending then
               C.Attempted := True;
               Output.Ignored := False;
            end if;
         when Error_After_Send =>
            if C.Phase = Sent then
               Finish (Unknown);
            end if;
         when Duplicate_Ack | Ack_For_Unknown_Command =>
            null;
         when Fallback_To_Rest =>
            if C.Phase = Sent then
               --  The link dropped after the write: never resend.
               Finish (Unknown);
            elsif C.Transport = Falcon then
               C.Transport := Rest;
               Output.Ignored := False;
            end if;
         when Abandon =>
            if C.Phase = Pending then
               Finish (Rejected);
            end if;
         when Tick =>
            if C.Phase = Sent and then Elapsed_Ms >= C.Ack_Timeout_Ms then
               Finish (Unknown);
            end if;
      end case;
   end Settle_Step;

   procedure Settle_And_Release
     (C          : in out Command_Settle;
      Slots      : in out Worker_Slot_State;
      Event      : Settle_Event;
      Output     : out Settle_Output;
      Elapsed_Ms : Natural := 0)
   is
   begin
      Settle_Step (C, Event, Output, Elapsed_Ms);
      if Output.Release_Slot then
         Release_Slots (Slots, 1);
      end if;
   end Settle_And_Release;

end Camunda_Contract;
