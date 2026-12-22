#pragma once
#define ENGINE_API __declspec(dllexport)
#define MAX_OF(a, b) ((a) > (b) ? (a) : (b))

UCLASS(Blueprintable)
class ENGINE_API AActor : public UObject
{
    GENERATED_BODY()

public:
    UPROPERTY(EditAnywhere, Category = "Health")
    int32 Health;

    UFUNCTION(BlueprintCallable)
    virtual void Tick(float DeltaSeconds);

    TObjectPtr<UMesh> Mesh;
};

ENGINE_API void Spawn(void);
typedef struct Legacy { int a; } LegacyT;
struct Forward;
void UseForward(struct Forward* f);
extern "C" {
int c_api(int x);
}
