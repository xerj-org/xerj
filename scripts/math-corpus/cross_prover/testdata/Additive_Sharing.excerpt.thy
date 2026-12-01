theory Additive_Sharing
  imports
    CryptHOL.CryptHOL
    Finite_Number_Type
begin

datatype Role = Party1 | Party2 | Party3

lemma Role_exhaust'[dest!]:
  "r \<noteq> Party1 \<Longrightarrow> r \<noteq> Party2 \<Longrightarrow> r \<noteq> Party3 \<Longrightarrow> False"
  using Role.exhaust by blast

lemma Role_exhaust:
  "(r1::Role)\<noteq>r2 \<Longrightarrow> r2\<noteq>r3 \<Longrightarrow> r3\<noteq>r1 \<Longrightarrow> r=r1 \<or> r=r2 \<or> r=r3"
  by (metis Role.exhaust)

type_synonym 'a sharing = "Role \<Rightarrow> 'a"

instance Role :: finite
  apply (standard)
  by (metis (full_types) Role.exhaust ex_new_if_finite finite.intros(1) finite_insert insert_iff)

definition map_sharing :: "('a \<Rightarrow> 'b) \<Rightarrow> 'a sharing \<Rightarrow> 'b sharing" where
  "map_sharing f x = f \<circ> x"

definition get_party :: "Role \<Rightarrow> 'a sharing \<Rightarrow> 'a" where
  "get_party r x = x r"

lemma map_sharing_sel[simp]:
  "get_party r (map_sharing f x) = f (get_party r x)"
  unfolding get_party_def map_sharing_def comp_def ..

definition make_sharing' :: "Role \<Rightarrow> Role \<Rightarrow> Role \<Rightarrow> 'a \<Rightarrow> 'a \<Rightarrow> 'a \<Rightarrow> 'a sharing" where
  "make_sharing' r1 r2 r3 x1 x2 x3 = undefined(r1:=x1, r2:=x2, r3:=x3)"

abbreviation "make_sharing \<equiv> make_sharing' Party1 Party2 Party3"

lemma make_sharing'_sel:
  assumes "r1 \<noteq> r2" "r2 \<noteq> r3" "r3 \<noteq> r1"
  shows
    "get_party r1 (make_sharing' r1 r2 r3 x1 x2 x3) = x1"
    "get_party r2 (make_sharing' r1 r2 r3 x1 x2 x3) = x2"
    "get_party r3 (make_sharing' r1 r2 r3 x1 x2 x3) = x3"
  unfolding make_sharing'_def get_party_def
  using assms by simp_all

lemma make_sharing_sel[simp]:
  shows
    "get_party Party1 (make_sharing x1 x2 x3) = x1"
    "get_party Party2 (make_sharing x1 x2 x3) = x2"
    "get_party Party3 (make_sharing x1 x2 x3) = x3"
  by (simp_all add: make_sharing'_sel)

primrec next_role where
  "next_role Party1 = Party2"
| "next_role Party2 = Party3"
| "next_role Party3 = Party1"

primrec prev_role where
  "prev_role Party1 = Party3"
| "prev_role Party2 = Party1"
| "prev_role Party3 = Party2"

lemma next_sharing_neq_self[simp]:
  "next_role r = r \<longleftrightarrow> False" "r = next_role r \<longleftrightarrow> False"
  by (cases r; simp)+

lemma prev_sharing_neq_self[simp]:
  "prev_role r = r \<longleftrightarrow> False" "r = prev_role r \<longleftrightarrow> False"
  by (cases r; simp)+

lemma next_sharing_neq_prev[simp]:
  "next_role r = prev_role r \<longleftrightarrow> False" "prev_role r = next_role r \<longleftrightarrow> False"
  by (cases r; simp)+

lemma role_otherE:
  obtains r :: Role where "r0\<noteq>r" "r\<noteq>r1" 
  by (cases r0; cases r1) auto

lemma make_sharing_sel_p2:
  shows
    "get_party (prev_role r) (make_sharing' (prev_role r) r (next_role r) x1 x2 x3) = x1"
    "get_party r             (make_sharing' (prev_role r) r (next_role r) x1 x2 x3) = x2"
    "get_party (next_role r) (make_sharing' (prev_role r) r (next_role r) x1 x2 x3) = x3"
 using make_sharing'_sel[of "prev_role r" r "next_role r" x1 x2 x3, simplified] .

lemma sharing_cases[cases type]:
  obtains x1 x2 x3 where "s = make_sharing x1 x2 x3"
  subgoal premises P
    apply (rule P[of "s Party1" "s Party2" "s Party3"])
    apply (rule ext)
    subgoal for p
      unfolding make_sharing'_def by (cases p; simp)
    done
  done

lemma sharing_cases':
  assumes "p1\<noteq>p2" "p2\<noteq>p3" "p3\<noteq>p1"
  obtains x1 x2 x3 where "s = make_sharing' p1 p2 p3 x1 x2 x3"
  subgoal premises P
    apply (rule P[of "s p1" "s p2" "s p3"])
    apply (rule ext)
    subgoal for p
      unfolding make_sharing'_def using assms Role_exhaust by (cases p; auto)
    done
  done

lemma make_sharing_collapse[simp]:
  "make_sharing (get_party Party1 s) (get_party Party2 s) (get_party Party3 s) = s"
  by (cases s) simp

lemma sharing_eqI':
  "\<lbrakk>get_party Party1 x = get_party Party1 y;
    get_party Party2 x = get_party Party2 y;
    get_party Party3 x = get_party Party3 y\<rbrakk>
  \<Longrightarrow> x = y"
  apply (rule ext)
  subgoal for r
    unfolding get_party_def by (cases r; simp)
  done
